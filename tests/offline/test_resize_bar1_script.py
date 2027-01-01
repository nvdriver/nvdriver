#!/usr/bin/env python3
"""Runs tools/resize-bar1.sh against a fake /sys and /run: what it does while nobody reads its output, and which
devices keep it from removing a root port. The GPU's config space is a plain file."""
import fcntl
import os
import pathlib
import struct
import subprocess
import tempfile
import time
import unittest

SCRIPT = pathlib.Path(__file__).resolve().parents[2] / "tools/resize-bar1.sh"
PORT, GPU = "0000:00:01.0", "0000:01:00.0"
STUBS = {
    "lspci": f'echo "{GPU} VGA compatible controller"',
    "modprobe": 'echo "$*" >> "$FAKE/modprobe"',
    "fuser": 'touch "$FAKE/unloading"',
    **dict.fromkeys(("systemctl", "lsmod", "sleep", "dmesg"), ":"),
}


class ResizeBar1(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.fake = pathlib.Path(tmp.name)
        self.port = self.fake / "sys/devices/pci0000:00" / PORT
        gpu = self.port / GPU
        for d in (gpu, self.fake / "sys/bus/pci/devices", self.fake / "run", self.fake / "bin"):
            d.mkdir(parents=True)
        for name, d in ((PORT, self.port), (GPU, gpu)):
            (self.fake / "sys/bus/pci/devices" / name).symlink_to(d)
        (gpu / "vendor").write_text("0x10de\n")
        (gpu / "resource").write_text("0 0 0\n0x1000000000 0x10ffffffff 0x14220c\n")
        self.config = gpu / "config"
        cfg = bytearray(4096)
        struct.pack_into("<IIII", cfg, 0, 0x1E8710DE, 0x7, 0x03000000, 0)
        # Resizable BAR capability: BAR1 of 64 MiB to 4 GiB, now 256 MiB
        struct.pack_into("<III", cfg, 0x100, 0x00010015, 0x1FC0 << 4, 1 << 5 | 8 << 8 | 1)
        self.config.write_bytes(cfg)
        for name, body in STUBS.items():
            (self.fake / "bin" / name).write_text(f"#!/bin/sh\n{body}\n")
            (self.fake / "bin" / name).chmod(0o755)
        text = SCRIPT.read_text().replace("/sys/", f"{self.fake}/sys/").replace("/run/", f"{self.fake}/run/")
        self.script = self.fake / "resize.sh"
        self.script.write_text(text)
        self.env = {"PATH": f"{self.fake}/bin:{os.environ['PATH']}", "FAKE": str(self.fake)}

    def run_with_a_full_pipe(self):
        """The script after it loaded the driver again, and the read end of its output pipe, full since the unload."""
        # stop the script where it unloads the driver, fill the pipe, and let it go on
        with open(self.fake / "bin/fuser", "a") as f:
            f.write('until [ -e "$FAKE/full" ]; do /bin/sleep 0.01; done\n')
        r, w = os.pipe()
        p = subprocess.Popen(["bash", self.script, "--yes"], stdout=w, stderr=w, env=self.env)
        self.addCleanup(p.kill)
        self.wait("unloading")
        os.set_blocking(w, False)
        for size in (4096, 1):
            try:
                while True:
                    os.write(w, b"x" * size)
            except BlockingIOError:
                pass
        os.set_blocking(w, True)
        os.close(w)
        (self.fake / "full").touch()
        self.wait("modprobe")
        return p, r

    def test_the_modules_that_stay_unloaded_are_named(self):
        (self.fake / "loaded").write_text("nvidia_rs_drm \nnvidia_rs_modeset \nnvidia_uvm \n")
        (self.fake / "bin/lsmod").write_text('#!/bin/sh\ncat "$FAKE/loaded"\n')
        # nvidia_uvm stays loaded: it is not in the list
        (self.fake / "bin/rmmod").write_text(
            '#!/bin/sh\n[ "$1" != nvidia_uvm ] || exit 1\nsed -i "/^$1 /d" "$FAKE/loaded"\n')
        (self.fake / "bin/rmmod").chmod(0o755)
        p = subprocess.run(["bash", self.script, "--yes"], capture_output=True, text=True, env=self.env, timeout=20)
        self.assertIn("NOTE: unloaded and not loaded again: nvidia_rs_drm nvidia_rs_modeset.", p.stdout)

    def test_a_reader_that_stopped_reading_does_not_stop_the_resize(self):
        p, r = self.run_with_a_full_pipe()
        with open(self.fake / "run/nvidia-rs-desktop.lock") as lock:  # free although nobody reads yet
            end = time.monotonic() + 5
            while True:
                try:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except BlockingIOError:
                    self.assertLess(time.monotonic(), end, "the desktop lock is still held")
                    time.sleep(0.01)
        out = subprocess.run(["cat"], stdin=r, capture_output=True, text=True, timeout=20).stdout
        os.close(r)
        self.assertEqual(p.wait(timeout=20), 0, out[-2000:])
        self.assertIn("BAR1 -> 4096 MiB: OK", out)
        self.assertEqual((self.fake / "sys/bus/pci/rescan").read_text(), "1\n")
        cfg = self.config.read_bytes()
        self.assertEqual(struct.unpack_from("<I", cfg, 0x108)[0], 1 << 5 | 12 << 8 | 1)
        self.assertEqual(struct.unpack_from("<H", cfg, 4)[0], 0x5)  # decode is off until Linux assigns the new window

    def test_the_script_ends_when_nobody_ever_reads(self):
        text = self.script.read_text()
        self.assertEqual(text.count("-s KILL 10 "), 1)
        self.script.write_text(text.replace("-s KILL 10 ", "-s KILL 0.1 "))
        p, r = self.run_with_a_full_pipe()
        self.assertEqual(p.wait(timeout=20), 0)
        os.close(r)
        self.assertIn("4096 MiB: OK", (self.fake / "run/nvidia-rs-resize-bar1.log").read_text())

    def test_without_a_log_the_driver_stays_loaded(self):
        (self.fake / "run/nvidia-rs-resize-bar1.log").mkdir()
        r = subprocess.run(["bash", self.script, "--yes"], capture_output=True, text=True, env=self.env, timeout=30)
        self.assertEqual(r.returncode, 1)
        self.assertIn("nothing changed", r.stdout)
        self.assertFalse((self.fake / "unloading").exists())

    def test_a_failure_on_one_gpu_gives_the_other_its_old_state_back(self):
        other = self.port / "0000:01:01.0"
        other.mkdir()
        (self.fake / "sys/bus/pci/devices" / other.name).symlink_to(other)
        (other / "vendor").write_text("0x10de\n")
        old = self.config.read_bytes()
        (other / "config").write_bytes(old[:0x100] + bytes(4096 - 0x100))  # no ReBAR capability
        with open(self.fake / "bin/lspci", "a") as f:
            f.write(f'echo "{other.name} VGA compatible controller"\n')
        r = subprocess.run(["bash", self.script, "--yes"], capture_output=True, text=True, env=self.env, timeout=30)
        self.assertEqual(r.returncode, 1)
        self.assertIn("4096 MiB: OK", r.stdout)
        self.assertIn("nothing removed", r.stdout)
        self.assertEqual(self.config.read_bytes(), old)
        self.assertTrue((self.fake / "modprobe").exists())
        self.assertFalse((self.port / "remove").exists())

    def loaded_driver(self, unbind_works=True):
        """A loaded nvidia_rs that is bound to the GPU: rmmod refuses it until the GPU is unbound, as the kernel does."""
        driver, module = self.fake / "sys/bus/pci/drivers/nvidia_rs", self.fake / "sys/module/nvidia_rs"
        for d in (driver, module / "holders"):
            d.mkdir(parents=True)
        (driver / GPU).symlink_to(self.port / GPU)
        (module / "refcnt").write_text("0\n")
        (self.fake / "loaded").touch()
        done = f'grep -qx {GPU} "{driver}/unbind"' if unbind_works else "false"
        for name, body in {
            "lsmod": '[ ! -e "$FAKE/loaded" ] || echo "nvidia_rs 1 1"',
            "rmmod": f'[ "$1" = nvidia_rs ] && {done} 2>/dev/null && rm "$FAKE/loaded"',
        }.items():
            (self.fake / "bin" / name).write_text(f"#!/bin/sh\n{body}\n")
            (self.fake / "bin" / name).chmod(0o755)
        return driver, module

    def run_script(self):
        return subprocess.run(["bash", self.script, "--yes"], capture_output=True, text=True, env=self.env, timeout=30)

    def test_nothing_happens_without_confirmation(self):
        for args in ([], ["--yes", "--no"], ["-y"]):
            r = subprocess.run(["bash", self.script, *args], capture_output=True, text=True, env=self.env, timeout=30)
            self.assertEqual(r.returncode, 2)
            self.assertIn("--yes", r.stderr)
        self.assertFalse((self.fake / "run/nvidia-rs-resize-bar1.log").exists())
        self.assertFalse((self.fake / "modprobe").exists())

    def test_reload_after_another_module_refuses_to_unload(self):
        driver, _ = self.loaded_driver()
        with open(self.fake / "bin/lsmod", "a") as f:
            f.write('\necho "nouveau 1 1"\n')
        with open(self.fake / "bin/rmmod", "a") as f:
            f.write('if [ "$1" = nvidia_rs ]; then rm -rf "$FAKE/sys/bus/pci/drivers/nvidia_rs"; fi\n')
        with open(self.fake / "bin/modprobe", "a") as f:
            f.write('mkdir "$FAKE/sys/bus/pci/drivers/nvidia_rs"\n')
        self.assertEqual(self.run_script().returncode, 1)
        self.assertEqual((self.fake / "modprobe").read_text(), "nvidia_rs\n")
        self.assertEqual((driver / "bind").read_text(), f"{GPU}\n")

    def test_no_reload_when_the_gpu_was_replaced(self):
        driver, _ = self.loaded_driver()
        gpu = self.port / GPU
        with open(self.fake / "bin/lsmod", "a") as f:
            f.write('\necho "nouveau 1 1"\n')
        with open(self.fake / "bin/rmmod", "a") as f:
            f.write(f'if [ "$1" = nvidia_rs ]; then mv "{gpu}" "$FAKE/removed" && cp -r "$FAKE/removed" "{gpu}"; fi\n')
        r = self.run_script()
        self.assertEqual(r.returncode, 1)
        self.assertIn(f"not the GPU that was unbound: {GPU}.", r.stdout)
        self.assertFalse((self.fake / "modprobe").exists())
        self.assertFalse((driver / "bind").exists())

    def test_rollback_uses_the_original_config(self):
        old = self.config.read_bytes()
        replacement = bytearray(old)
        replacement[4] = 5
        with open(self.fake / "bin/lspci", "a") as f:
            f.write('echo "0000:01:01.0 VGA compatible controller"\n')
        text = self.script.read_text().replace("if not ok:", f"""if not ok:
        os.rename('{self.config}', '{self.fake}/original')
        open('{self.config}', 'wb').write({bytes(replacement)!r})""")
        self.script.write_text(text)
        self.assertEqual(self.run_script().returncode, 1)
        self.assertEqual(self.config.read_bytes(), replacement)
        self.assertEqual((self.fake / "original").read_bytes(), old)

    def test_a_bound_driver_is_unbound_before_the_unload(self):
        self.loaded_driver()
        r = self.run_script()
        self.assertEqual(r.returncode, 0, r.stdout)
        self.assertIn("BAR1 -> 4096 MiB: OK", r.stdout)

    def test_a_driver_that_stays_loaded_gets_its_gpu_back(self):
        driver, _ = self.loaded_driver(unbind_works=False)
        old = self.config.read_bytes()
        r = self.run_script()
        self.assertEqual(r.returncode, 1)
        self.assertIn("nvidia_rs module still loaded", r.stdout)
        self.assertEqual((driver / "bind").read_text(), f"{GPU}\n")
        self.assertEqual(self.config.read_bytes(), old)

    def test_a_driver_that_stays_loaded_does_not_get_another_gpu_at_the_same_address(self):
        driver, _ = self.loaded_driver(unbind_works=False)
        gpu = self.port / GPU
        (self.fake / "bin/rmmod").write_text(f'#!/bin/sh\nmv "{gpu}" "$FAKE/removed" && cp -r "$FAKE/removed" "{gpu}"\nfalse\n')
        r = self.run_script()
        self.assertEqual(r.returncode, 1)
        self.assertIn(f"{GPU}: not bound to nvidia_rs again", r.stdout)
        self.assertFalse((driver / "bind").exists())

    def test_a_module_on_top_of_the_driver_keeps_the_gpu_bound(self):
        driver, module = self.loaded_driver()
        (module / "holders/nvidia_rs_modeset").mkdir()
        r = self.run_script()
        self.assertEqual(r.returncode, 1)
        self.assertIn("still used by: nvidia_rs_modeset", r.stdout)
        self.assertFalse((driver / "unbind").exists())

    def wait(self, name):
        end = time.monotonic() + 20
        while not (self.fake / name).exists():
            self.assertLess(time.monotonic(), end, f"the script never got to {name}")
            time.sleep(0.01)

    def test_a_deeply_nested_foreign_device_keeps_the_port(self):
        deep = self.port.joinpath(*(f"0000:{i:02x}:00.0" for i in range(2, 14)))
        deep.mkdir(parents=True)
        (deep / "vendor").write_text("0x144d\n")
        r = subprocess.run(["bash", self.script, "--yes"], capture_output=True, text=True, env=self.env, timeout=30)
        self.assertEqual(r.returncode, 1)
        self.assertIn("non-NVIDIA devices share", r.stdout)
        self.assertFalse((self.port / "remove").exists())


if __name__ == "__main__":
    unittest.main()
