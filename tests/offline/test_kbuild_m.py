#!/usr/bin/env python3
"""Offline tests for tools/kbuild_m.sh (the space-free M= path mirror).

The kernel's external-module build rejects an M= value containing whitespace
and re-derives the physical path with $(realpath), which resolves symlinks;
kbuild_m.sh mirrors a spaced kernel-open directory into a space-free location
under $TMPDIR and moves artifacts between the mirror and the real tree. These
tests drive the script against fixture trees, with TMPDIR pointed at a test-
local directory so no mirror collides with a real build.
"""

from __future__ import annotations

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "tools" / "kbuild_m.sh"


class KbuildMTests(unittest.TestCase):
    def setUp(self) -> None:
        self.assertTrue(SCRIPT.is_file(), f"missing {SCRIPT}")
        # The fixtures live on a space-free physical base even when the suite
        # itself runs under a spaced TMPDIR: several tests assert that a plain
        # checkout passes through unmirrored, and mkdtemp would otherwise
        # inherit the spaced prefix. Tests that need spaces create them
        # explicitly below the fixture root.
        self.tmp = Path(tempfile.mkdtemp(prefix="kbuild-m-test-", dir="/tmp"))
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        # Every script call gets a test-local TMPDIR (and a PATH-independent
        # environment) so mirrors land where the test can clean them up.
        self.tmpdir = self.tmp / "tmpdir"
        self.tmpdir.mkdir()
        # Under a permissive inherited umask (0002) mkdir yields 0775, which
        # the script's base checks refuse as group-writable; 0700 holds under
        # any umask so the mirrors the tests assert on land here.
        self.tmpdir.chmod(0o700)

    def run_script(
        self,
        *args: str,
        tmpdir: str | None = None,
        path: str | None = None,
        cwd: str | None = None,
    ) -> subprocess.CompletedProcess:
        env = dict(os.environ)
        env["TMPDIR"] = tmpdir if tmpdir is not None else str(self.tmpdir)
        if path is not None:
            env["PATH"] = path + os.pathsep + env.get("PATH", "")
        return subprocess.run(
            ["sh", str(SCRIPT), *args],
            capture_output=True,
            text=True,
            env=env,
            cwd=cwd,
            timeout=60,
        )

    def make_repo(self, base: Path, name: str) -> Path:
        """A fixture checkout: <base>/<name>/{src,kernel-open} with kernel-open
        holding one plain file, one plain object directory and the two M=
        target directories the Makefile names."""
        repo = base / name
        (repo / "src" / "nvidia" / "src").mkdir(parents=True)
        ko = repo / "kernel-open"
        (ko / "nvidia").mkdir(parents=True)
        (ko / "uvm_bridge").mkdir()
        (ko / "modeset_bridge").mkdir()
        (ko / "Kbuild").write_text("obj-m += nvidia/\n")
        (ko / "nvidia" / "pci_driver.c").write_text("/* source */\n")
        (ko / "uvm_bridge" / "Kbuild").write_text("# bridge\n")
        (ko / "modeset_bridge" / "Kbuild").write_text("# bridge\n")
        return repo

    def test_space_free_path_passes_through_untouched(self) -> None:
        repo = self.make_repo(self.tmp, "plain-repo")
        result = self.run_script("mirror", str(repo / "kernel-open"))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(result.stdout.strip(), str(repo / "kernel-open"))
        # Nothing was mirrored: the mirror root is the real directory itself.
        self.assertTrue((repo / "kernel-open" / "nvidia").is_dir())
        self.assertFalse((repo / "kernel-open" / "nvidia").is_symlink())
        # sync/unsync with mirror == real are no-ops.
        for mode in ("sync", "unsync"):
            done = self.run_script(mode, str(repo / "kernel-open"), str(repo / "kernel-open"))
            self.assertEqual(done.returncode, 0, done.stderr)

    def test_spaced_path_mirrors_with_symlinks_and_real_bridge_dirs(self) -> None:
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script(
            "mirror", str(repo / "kernel-open"), "uvm_bridge", "modeset_bridge"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.assertNotIn(" ", str(mirror))
        self.assertTrue(mirror.is_dir())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        ko = repo / "kernel-open"
        # Plain entries are symlinks back into the real tree.
        self.assertTrue((mirror / "Kbuild").is_symlink())
        self.assertEqual((mirror / "Kbuild").read_text(), "obj-m += nvidia/\n")
        self.assertTrue((mirror / "nvidia").is_symlink())
        self.assertTrue((mirror / "nvidia" / "pci_driver.c").is_file())
        # The M= targets are real directories whose contents are symlinked,
        # because realpath(M=) would resolve a symlinked bridge back to the
        # spaced path.
        for bridge in ("uvm_bridge", "modeset_bridge"):
            self.assertTrue((mirror / bridge).is_dir())
            self.assertFalse((mirror / bridge).is_symlink())
            self.assertTrue((mirror / bridge / "Kbuild").is_symlink())
        # The repo's src/ is linked next to the mirror root: the modeset
        # bridge Kbuild probe walks out of the M root to find driver profiles.
        self.assertTrue((mirror.parent / "src").is_symlink())
        self.assertEqual(
            Path(os.readlink(mirror.parent / "src")).resolve(),
            (repo / "src").resolve(),
        )

    def test_mirror_is_stable_and_preserves_artifacts_and_replaces_broken_links(self) -> None:
        repo = self.make_repo(self.tmp, "space repo")
        first = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(first.returncode, 0, first.stderr)
        mirror = Path(first.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        # An artifact a build wrote into a bridge directory survives a re-run.
        artifact = mirror / "uvm_bridge" / "nvidia_rs_uvm_bridge.ko"
        artifact.write_bytes(b"\x7fELF fake")
        # A healthy link is kept as-is (not recreated), and a broken leftover
        # link for a current source entry is replaced with a healthy one.
        healthy = mirror / "nvidia"
        healthy_inode = healthy.stat().st_ino if not healthy.is_symlink() else os.lstat(healthy).st_ino
        (mirror / "Kbuild").unlink()
        (mirror / "Kbuild").symlink_to(repo / "kernel-open" / "does-not-exist")

        second = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(second.stdout.strip(), str(mirror))
        self.assertEqual(artifact.read_bytes(), b"\x7fELF fake")
        self.assertTrue((mirror / "Kbuild").is_symlink())
        self.assertTrue((mirror / "Kbuild").exists())
        self.assertEqual((mirror / "Kbuild").read_text(), "obj-m += nvidia/\n")
        self.assertEqual(
            os.lstat(mirror / "nvidia").st_ino if (mirror / "nvidia").is_symlink() else healthy.stat().st_ino,
            healthy_inode,
        )
        self.assertTrue((mirror / "nvidia" / "pci_driver.c").is_file())

    def test_space_free_symlink_into_spaced_tree_still_mirrors(self) -> None:
        repo = self.make_repo(self.tmp, "space repo")
        link = self.tmp / "plain-link"
        link.symlink_to(repo / "kernel-open", target_is_directory=True)
        result = self.run_script("mirror", str(link), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)
        # The M= string had no space, but $(realpath M=) does: the kernel
        # walls are on the resolved path, so this must mirror too.
        self.assertNotIn(" ", str(mirror))
        self.assertTrue((mirror / "uvm_bridge").is_dir())

    def test_spaced_tmpdir_falls_back_to_plain_tmp(self) -> None:
        repo = self.make_repo(self.tmp, "space repo")
        spaced_tmp = self.tmp / "spaced tmp"
        spaced_tmp.mkdir()
        result = self.run_script("mirror", str(repo / "kernel-open"), tmpdir=str(spaced_tmp))
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.assertNotIn(" ", str(mirror))
        self.assertEqual(mirror.parent.parent, Path("/tmp"))
        shutil.rmtree(mirror.parent, ignore_errors=True)

    def test_tmpdir_symlink_into_spaced_dir_falls_back_to_plain_tmp(self) -> None:
        # A space-free TMPDIR that resolves through a symlink into a spaced
        # directory would still put the mirror on a spaced path.
        repo = self.make_repo(self.tmp, "space repo")
        spaced_tmp = self.tmp / "spaced tmp"
        spaced_tmp.mkdir()
        link_tmp = self.tmp / "link-tmp"
        link_tmp.symlink_to(spaced_tmp, target_is_directory=True)
        result = self.run_script("mirror", str(repo / "kernel-open"), tmpdir=str(link_tmp))
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.assertNotIn(" ", str(mirror))
        self.assertEqual(mirror.parent.parent, Path("/tmp"))
        shutil.rmtree(mirror.parent, ignore_errors=True)

    def test_sync_copies_artifacts_and_unsync_removes_them(self) -> None:
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "Module.symvers").write_text("0x1\tsym\tEXPORT\t\n")
        (mirror / "uvm_bridge" / "nvidia_rs_uvm_bridge.mod.c").write_text("// gen\n")

        synced = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(synced.returncode, 0, synced.stderr)
        self.assertTrue((real / "uvm_bridge" / "Module.symvers").is_file())
        self.assertTrue((real / "uvm_bridge" / "nvidia_rs_uvm_bridge.mod.c").is_file())
        # The manifest lives in the real tree, beside the copies it describes.
        self.assertTrue((real / ".kbuild-sync-manifest").is_file())
        # Sources are symlinks in the mirror, so a plain find never copies
        # them back: the real tree gained exactly the two artifacts and the
        # bridge Kbuild is still the original file, byte for byte.
        self.assertEqual(
            sorted(p.name for p in (real / "uvm_bridge").iterdir()),
            ["Kbuild", "Module.symvers", "nvidia_rs_uvm_bridge.mod.c"],
        )
        self.assertEqual((real / "uvm_bridge" / "Kbuild").read_text(), "# bridge\n")

        unsynced = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(unsynced.returncode, 0, unsynced.stderr)
        self.assertFalse((real / "uvm_bridge" / "Module.symvers").exists())
        self.assertFalse((real / "uvm_bridge" / "nvidia_rs_uvm_bridge.mod.c").exists())
        self.assertFalse((real / ".kbuild-sync-manifest").exists())
        self.assertFalse((mirror / ".kbuild-sync-manifest").exists())
        # The real sources are untouched.
        self.assertTrue((real / "uvm_bridge" / "Kbuild").is_file())

    def test_unsync_refuses_a_missing_mirror_and_cleans_once_it_is_back(self):
        # The clean sweep reaches the checkout's artifacts through the
        # mirror's links, so a missing mirror must fail BEFORE any
        # destructive step -- keeping the manifest and the artifacts for a
        # retry -- instead of exiting 0 after removing the manifest and
        # stranding whatever only the sweep could reach. make refreshes
        # the mirror lazily before every build and clean, so the retry is
        # one command away.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"

        (mirror / "uvm_bridge" / "Module.symvers").write_text("0x1\tsym\tEXPORT\t\n")
        synced = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(synced.returncode, 0, synced.stderr)
        self.assertTrue((real / "uvm_bridge" / "Module.symvers").is_file())

        shutil.rmtree(mirror)
        missing = self.run_script("unsync", str(mirror), str(real))
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn("is missing", missing.stderr)
        # The cleanup state survived for the retry: neither the ledger nor
        # the artifact it describes was touched.
        self.assertTrue((real / "uvm_bridge" / "Module.symvers").is_file())
        self.assertTrue((real / ".kbuild-sync-manifest").is_file())

        rebuilt = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(rebuilt.returncode, 0, rebuilt.stderr)
        mirror = Path(rebuilt.stdout.strip())
        unsynced = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(unsynced.returncode, 0, unsynced.stderr)
        self.assertFalse((real / "uvm_bridge" / "Module.symvers").exists())
        self.assertFalse((real / ".kbuild-sync-manifest").exists())

    def test_sync_fails_when_an_artifact_copy_fails(self):
        # find -exec does not propagate a failed cp; sync must fail on the
        # incomplete publication. Every file the failed run recorded (copies
        # that landed, or landed only partially) must still be removable by
        # unsync. A PATH-injected cp that performs the copy then reports
        # failure exercises this as root too, where a read-only directory
        # would not block the copy.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "Module.symvers").write_text("0x1\tsym\tEXPORT\t\n")
        (mirror / "uvm_bridge" / "nvidia_rs_uvm_bridge.mod.c").write_text("// gen\n")

        shim_dir = self.tmp / "cp-shim"
        shim_dir.mkdir()
        shim = shim_dir / "cp"
        shim.write_text(
            "#!/bin/sh\n"
            f'"{shutil.which("cp")}" "$@"\n'
            "rc=$?\n"
            'for a in "$@"; do\n'
            "    case $a in\n"
            "    *nvidia_rs_uvm_bridge.mod.c*) rc=1 ;;\n"
            "    esac\n"
            "done\n"
            "exit $rc\n"
        )
        shim.chmod(0o755)

        synced = self.run_script("sync", str(mirror), str(real), path=str(shim_dir))
        self.assertNotEqual(synced.returncode, 0)
        manifest = real / ".kbuild-sync-manifest"
        self.assertTrue(manifest.is_file())
        recorded = manifest.read_text().split()
        self.assertIn("uvm_bridge/Module.symvers", recorded)
        # The failed copy's path stays unrecorded: the ledger covers
        # exactly the files that landed, so a user file placed at the
        # failed path is still refused as a collision by the next sync.
        self.assertNotIn("uvm_bridge/nvidia_rs_uvm_bridge.mod.c", recorded)

        # The failed run's ledger is complete enough to clean up: every
        # recorded file is removed even though the sync never succeeded.
        unsynced = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(unsynced.returncode, 0, unsynced.stderr)
        self.assertFalse((real / "uvm_bridge" / "Module.symvers").exists())
        self.assertFalse((real / "uvm_bridge" / "nvidia_rs_uvm_bridge.mod.c").exists())
        self.assertFalse(manifest.exists())

    def test_sync_stages_copies_so_a_failed_copy_leaves_no_partial(self):
        # A cp that fails halfway (RLIMIT_FSIZE, a full disk) must not leave a
        # truncated destination behind: the manifest records the SOURCE digest,
        # so unsync reads the partial as a user replacement and keeps it, and
        # the next sync refuses it as an unrecorded collision. Copies are
        # staged beside their destination and published with mv; a failed copy
        # removes its stage and the previous content stands.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "Module.symvers").write_text("0x1\tsym\tEXPORT\t\n")
        mod_c = mirror / "uvm_bridge" / "nvidia_rs_uvm_bridge.mod.c"
        mod_c.write_text("// first build\n")

        synced = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(synced.returncode, 0, synced.stderr)

        # A cp shim that writes only the first 4 bytes of a matching source
        # and then fails. The staged copy keeps the artifact's name inside
        # the private staging directory, so the match carries a trailing
        # wildcard.
        shim_dir = self.tmp / "partial-cp-shim"
        shim_dir.mkdir()
        shim = shim_dir / "cp"
        shim.write_text(
            "#!/bin/sh\n"
            'prev=\n'
            'last=\n'
            'for a in "$@"; do\n'
            "    prev=$last\n"
            "    last=$a\n"
            "done\n"
            "case $last in\n"
            "    *nvidia_rs_uvm_bridge.mod.c*)\n"
            '        head -c 4 -- "$prev" >"$last"\n'
            "        exit 1\n"
            "        ;;\n"
            "esac\n"
            f'exec "{shutil.which("cp")}" "$@"\n'
        )
        shim.chmod(0o755)

        mod_c.write_text("// second build, longer than the truncation\n")
        failed = self.run_script("sync", str(mirror), str(real), path=str(shim_dir))
        self.assertNotEqual(failed.returncode, 0)
        # The published file still holds the previous successful copy.
        self.assertEqual(
            (real / "uvm_bridge" / "nvidia_rs_uvm_bridge.mod.c").read_text(),
            "// first build\n",
        )
        self.assertEqual(
            (real / "uvm_bridge" / "Module.symvers").read_text(), "0x1\tsym\tEXPORT\t\n"
        )
        leftovers = [
            p.name for p in (real / "uvm_bridge").iterdir() if ".tmp." in p.name
        ]
        leftovers += [
            p.name for p in real.iterdir() if p.name.startswith(".kbuild-sync-stage.")
        ]
        self.assertEqual(leftovers, [])

        # With no destination to preserve, the failed copy leaves nothing.
        (real / "uvm_bridge" / "nvidia_rs_uvm_bridge.mod.c").unlink()
        failed = self.run_script("sync", str(mirror), str(real), path=str(shim_dir))
        self.assertNotEqual(failed.returncode, 0)
        self.assertFalse(
            (real / "uvm_bridge" / "nvidia_rs_uvm_bridge.mod.c").exists()
        )
        leftovers = [
            p.name for p in (real / "uvm_bridge").iterdir() if ".tmp." in p.name
        ]
        leftovers += [
            p.name for p in real.iterdir() if p.name.startswith(".kbuild-sync-stage.")
        ]
        self.assertEqual(leftovers, [])

        unsynced = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(unsynced.returncode, 0, unsynced.stderr)

    def test_mirror_succeeds_under_a_permissive_umask(self):
        # mkdir applies the umask, so under umask 0002 a default mkdir would
        # create group-writable (0775) mirror directories that the ownership
        # check then refuses -- every spaced build on such a machine would
        # stop. New mirror levels are created with an explicit 0700.
        repo = self.make_repo(self.tmp, "space repo")
        old = os.umask(0o002)
        try:
            result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        finally:
            os.umask(old)
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)
        self.assertEqual(mirror.parent.stat().st_mode & 0o777, 0o700)
        self.assertEqual(mirror.stat().st_mode & 0o777, 0o700)

    def test_spaced_tmpdir_resolving_to_a_plain_dir_is_used(self):
        # A TMPDIR with a space that resolves through a symlink to a plain
        # directory is safe: the mirror is built under the resolved location,
        # so the M= path stays space-free without falling back to /tmp.
        repo = self.make_repo(self.tmp, "space repo")
        plain_tmp = self.tmp / "plain-tmp"
        plain_tmp.mkdir()
        # Explicit mode: the script refuses a group/other-writable base
        # (no sticky bit) even under a umask 002 test run.
        plain_tmp.chmod(0o755)
        alias_tmp = self.tmp / "spaced alias"
        alias_tmp.symlink_to(plain_tmp, target_is_directory=True)
        result = self.run_script("mirror", str(repo / "kernel-open"), tmpdir=str(alias_tmp))
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.assertNotIn(" ", str(mirror))
        self.assertEqual(mirror.parent.parent, plain_tmp)
        shutil.rmtree(mirror.parent, ignore_errors=True)

    def test_sync_refuses_an_unrecorded_collision_and_keeps_a_recorded_one(self):
        # A stale mirror artifact at a path a later checkout now tracks must
        # not overwrite the tracked source: the manifest would record it and
        # unsync would delete the source. A destination an earlier sync
        # already recorded is still safe to overwrite.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "Module.symvers").write_text("mirror artifact\n")
        (real / "uvm_bridge" / "Module.symvers").write_text("tracked source\n")

        refused = self.run_script("sync", str(mirror), str(real))
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("collide", refused.stderr)
        self.assertEqual(
            (real / "uvm_bridge" / "Module.symvers").read_text(), "tracked source\n"
        )
        self.assertFalse((real / ".kbuild-sync-manifest").exists())

        # Once the manifest records the path as an earlier sync's output --
        # and the file still matches that record -- the same destination is
        # overwritten normally. Entries are "<cksum><TAB><path>"; the guard
        # reads the path field and the copy loop the digest (a replacement
        # made after the record is refused -- see the test below).
        digest = subprocess.run(
            ["cksum"], input="tracked source\n", capture_output=True, text=True
        ).stdout.split()[0]
        (real / ".kbuild-sync-manifest").write_text(
            f"{digest}\tuvm_bridge/Module.symvers\n"
        )
        synced = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(synced.returncode, 0, synced.stderr)
        self.assertEqual(
            (real / "uvm_bridge" / "Module.symvers").read_text(), "mirror artifact\n"
        )

    def test_sync_with_no_artifacts_succeeds(self):
        # A fresh mirror holds only symlinks and bridge directories: the copy
        # loop never runs, so the manifest must be created before the copies
        # and the empty sync must still complete.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        synced = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(synced.returncode, 0, synced.stderr)
        unsynced = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(unsynced.returncode, 0, unsynced.stderr)
        self.assertFalse((real / ".kbuild-sync-manifest").exists())

    def test_sync_does_not_copy_when_recording_fails(self):
        # An artifact copied without a manifest entry would be refused as a
        # collision by the next sync and missed by unsync: the entry is
        # recorded after the rename, and a failed record takes the published
        # file back out. A manifest that is a directory blocks the append for
        # every uid, root included.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "Module.symvers").write_text("0x1\tsym\tEXPORT\t\n")
        (real / ".kbuild-sync-manifest").mkdir()
        try:
            synced = self.run_script("sync", str(mirror), str(real))
        finally:
            (real / ".kbuild-sync-manifest").rmdir()
        self.assertNotEqual(synced.returncode, 0)
        self.assertFalse((real / "uvm_bridge" / "Module.symvers").exists())

    def test_unsafe_tmpdir_base_falls_back_to_plain_tmp(self):
        # A base another local account can write through (group/other
        # writable, no sticky bit) lets that account rename the mirror
        # parent after the ownership checks pass; the script falls back to
        # /tmp, which is world-writable but sticky.
        repo = self.make_repo(self.tmp, "space repo")
        unsafe_tmp = self.tmp / "unsafe-tmp"
        unsafe_tmp.mkdir()
        unsafe_tmp.chmod(0o777)
        result = self.run_script("mirror", str(repo / "kernel-open"), tmpdir=str(unsafe_tmp))
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.assertNotIn(" ", str(mirror))
        self.assertEqual(mirror.parent.parent, Path("/tmp"))
        shutil.rmtree(mirror.parent, ignore_errors=True)

    def test_mirror_falls_back_when_an_ancestor_is_foreign_owned(self) -> None:
        # Ownership alone opens the rename hole that the mode bits do not:
        # an account can always write to the directories it owns, sticky bit
        # or not, so an ancestor owned by anyone other than the builder or
        # root must fall the chain back to /tmp like an unsafe mode does.
        # A find shim reports the test TMPDIR as foreign-owned (empty output
        # from the -uid probe) since chown needs root.
        repo = self.make_repo(self.tmp, "space repo")
        control = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(control.returncode, 0, control.stderr)
        control_mirror = Path(control.stdout.strip())
        self.assertEqual(control_mirror.parent.parent, self.tmpdir)
        shutil.rmtree(control_mirror.parent, ignore_errors=True)

        shim_dir = self.tmp / "find-shim"
        shim_dir.mkdir()
        shim = shim_dir / "find"
        shim.write_text(
            "#!/bin/sh\n"
            f'if [ "$1" = "{self.tmpdir}" ]; then\n'
            '    for a in "$@"; do\n'
            '        if [ "$a" = "-uid" ]; then\n'
            "            exit 0\n"
            "        fi\n"
            "    done\n"
            "fi\n"
            f'exec "{shutil.which("find")}" "$@"\n'
        )
        shim.chmod(0o755)

        result = self.run_script(
            "mirror",
            str(repo / "kernel-open"),
            "uvm_bridge",
            tmpdir=str(self.tmpdir),
            path=str(shim_dir),
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.assertNotIn(" ", str(mirror))
        self.assertEqual(mirror.parent.parent, Path("/tmp"))
        shutil.rmtree(mirror.parent, ignore_errors=True)

    def test_sync_refuses_a_destination_symlink(self):
        # cp writes through a destination symlink and would clobber its
        # target while the manifest records the link. The link is refused
        # whether or not the manifest lists the path.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "Module.symvers").write_text("mirror artifact\n")
        victim = self.tmp / "victim.txt"
        victim.write_text("precious\n")
        (real / "uvm_bridge" / "Module.symvers").symlink_to(victim)

        for recorded in (False, True):
            if recorded:
                (real / ".kbuild-sync-manifest").write_text(
                    "0\tuvm_bridge/Module.symvers\n"
                )
            synced = self.run_script("sync", str(mirror), str(real))
            self.assertNotEqual(synced.returncode, 0)
            self.assertIn("collide", synced.stderr)
            self.assertEqual(victim.read_text(), "precious\n")
            self.assertTrue((real / "uvm_bridge" / "Module.symvers").is_symlink())

    def test_unsync_keeps_an_artifact_that_was_replaced(self):
        # unsync removes a recorded path only while its content still
        # matches the digest sync recorded: a user file that replaced a
        # build output survives the clean.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "Module.symvers").write_text("0x1\tsym\tEXPORT\t\n")
        synced = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(synced.returncode, 0, synced.stderr)

        artifact = real / "uvm_bridge" / "Module.symvers"
        artifact.write_text("user-authored replacement\n")
        unsynced = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(unsynced.returncode, 0, unsynced.stderr)
        self.assertEqual(artifact.read_text(), "user-authored replacement\n")

    def test_unsync_sweep_spares_a_replaced_artifact(self):
        # The digest verdict only guards the manifest loop: the clean sweep
        # reaches the same path through the mirror's link and would delete
        # the user's replacement anyway. The paths the manifest loop spares
        # are carried into the sweep as a keep list.
        repo = self.make_repo(self.tmp, "space repo")
        real = repo / "kernel-open"
        artifact = real / "uvm_bridge" / "nvidia_rs_uvm_bridge.ko"
        artifact.write_text("user-authored replacement\n")

        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)
        # Recorded only now: mirror does not link a recorded path.
        (real / ".kbuild-sync-manifest").write_text(
            "0\tuvm_bridge/nvidia_rs_uvm_bridge.ko\n"
        )
        self.assertTrue((mirror / "uvm_bridge" / "nvidia_rs_uvm_bridge.ko").is_symlink())

        unsynced = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(unsynced.returncode, 0, unsynced.stderr)
        self.assertIn("no longer matches", unsynced.stderr)
        self.assertEqual(artifact.read_text(), "user-authored replacement\n")
        self.assertFalse((real / ".kbuild-sync-manifest").exists())
        # The verdict is persisted beside the real tree, not only in the
        # per-run keep list.
        self.assertTrue((real / ".kbuild-unsync-keep").is_file())

        # A second cleanup has no manifest left to classify anything: only
        # the persisted exclusion stands between the sweep and the user's
        # replacement, which the refreshed mirror links again.
        unsynced_again = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(unsynced_again.returncode, 0, unsynced_again.stderr)
        self.assertEqual(artifact.read_text(), "user-authored replacement\n")

    def test_unsync_stops_when_the_keep_list_cannot_be_created(self):
        # An exhausted tmp base can make mktemp fail: cleanup must stop
        # before removing the manifest, not sweep the replacements with no
        # keep list to spare them.
        repo = self.make_repo(self.tmp, "space repo")
        real = repo / "kernel-open"
        artifact = real / "uvm_bridge" / "nvidia_rs_uvm_bridge.ko"
        artifact.write_text("user-authored replacement\n")

        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)
        # Recorded only now: mirror does not link a recorded path.
        (real / ".kbuild-sync-manifest").write_text(
            "0\tuvm_bridge/nvidia_rs_uvm_bridge.ko\n"
        )

        shim_dir = self.tmp / "mktemp-shim"
        shim_dir.mkdir()
        shim = shim_dir / "mktemp"
        shim.write_text("#!/bin/sh\nexit 1\n")
        shim.chmod(0o755)

        failed = self.run_script("unsync", str(mirror), str(real), path=str(shim_dir))
        self.assertNotEqual(failed.returncode, 0)
        self.assertEqual(artifact.read_text(), "user-authored replacement\n")
        self.assertTrue((real / ".kbuild-sync-manifest").is_file())

    def test_sync_refuses_to_publish_through_a_redirected_directory(self):
        # The staged copy and its rename follow the destination's parent
        # directory: a checkout whose output directory is a symlink out of
        # the tree must not become a publication channel into storage the
        # checkout does not own.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "Module.symvers").write_text("artifact\n")
        outside = self.tmp / "redirected"
        outside.mkdir()
        shutil.rmtree(real / "uvm_bridge")
        (real / "uvm_bridge").symlink_to(outside)

        synced = self.run_script("sync", str(mirror), str(real))
        self.assertNotEqual(synced.returncode, 0)
        self.assertIn("outside the real tree", synced.stderr)
        self.assertEqual(list(outside.iterdir()), [])

    def test_sync_removes_a_staged_copy_when_a_signal_interrupts_it(self):
        # A signal that terminates the copying shell mid-batch would
        # otherwise strand the staged file in the real tree; neither a
        # later sync nor unsync removes a leftover staged name. The cp shim
        # creates the staged file and terminates the parent shell with
        # SIGTERM before reporting success.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "Module.symvers").write_text("artifact\n")

        shim_dir = self.tmp / "cp-shim"
        shim_dir.mkdir()
        shim = shim_dir / "cp"
        shim.write_text(
            "#!/bin/sh\n"
            'touch "$4"\n'
            'kill -TERM "$PPID"\n'
            "exit 0\n"
        )
        shim.chmod(0o755)

        synced = self.run_script("sync", str(mirror), str(real), path=str(shim_dir))
        self.assertNotEqual(synced.returncode, 0)
        leftovers = list(real.rglob("*.tmp.*"))
        leftovers += [
            p for p in real.iterdir() if p.name.startswith(".kbuild-sync-stage.")
        ]
        self.assertEqual(leftovers, [], f"stranded staged copies: {leftovers}")

    def test_mirror_accepts_a_relative_spaced_src(self):
        # The entry links resolve from the mirror's location, not the
        # caller's cwd: a relative src must be anchored before the links
        # are built or every target dangles inside the mirror.
        self.make_repo(self.tmp, "space repo")
        result = self.run_script(
            "mirror", "space repo/kernel-open", "uvm_bridge", cwd=str(self.tmp)
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)
        link = mirror / "Kbuild"
        self.assertTrue(link.is_symlink())
        self.assertTrue(link.exists(), "link target dangles inside the mirror")
        self.assertEqual(link.read_text(), "obj-m += nvidia/\n")

    def test_unsync_sweeps_real_outputs_behind_root_symlinks(self):
        # A checkout built before it moved to a spaced path has root-level
        # artifacts that the mirror links. rm on the mirror's link would
        # unlink the link and leave the real .ko behind: the sweep removes
        # the resolved target instead.
        repo = self.make_repo(self.tmp, "space repo")
        for name in ("nvidia_rs.ko", "nvidia_rs.mod.S"):
            (repo / "kernel-open" / name).write_text("artifact\n")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)
        self.assertTrue((mirror / "nvidia_rs.ko").is_symlink())

        unsynced = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(unsynced.returncode, 0, unsynced.stderr)
        for name in ("nvidia_rs.ko", "nvidia_rs.mod.S"):
            self.assertFalse((real / name).exists(), f"{name} survived the sweep")

    def test_unsync_sweep_leaves_a_checkout_symlink_pointing_outside(self):
        # Not every artifact-named symlink points back into the real tree:
        # a checkout can carry one into a scratch directory. Resolving and
        # removing the target would delete a file nobody mirrored, so only
        # links resolving inside the real tree are followed.
        repo = self.make_repo(self.tmp, "space repo")
        outside = self.tmp / "outside"
        outside.mkdir()
        external = outside / "external"
        external.write_text("owned by someone else\n")
        nvidia = repo / "kernel-open" / "nvidia"
        (nvidia / "shared.o").symlink_to(external)
        (nvidia / "nvidia_rs.o").write_text("artifact\n")

        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        unsynced = self.run_script("unsync", str(mirror), str(repo / "kernel-open"))
        self.assertEqual(unsynced.returncode, 0, unsynced.stderr)
        self.assertEqual(external.read_text(), "owned by someone else\n")
        self.assertTrue((nvidia / "shared.o").is_symlink())
        self.assertFalse((nvidia / "nvidia_rs.o").exists())

    @unittest.skipIf(os.geteuid() == 0, "root bypasses permission checks")
    def test_mirror_refuses_a_group_or_other_writable_directory(self):
        # The mirror name is predictable, so a foreign account could pre-create
        # it; an existing directory that is group/other writable (or not the
        # builder's) must stop the build instead of feeding kbuild planted
        # rules.
        repo = self.make_repo(self.tmp, "space repo")
        first = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(first.returncode, 0, first.stderr)
        mirror = Path(first.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        mirror.parent.chmod(0o775)
        second = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertNotEqual(second.returncode, 0)
        self.assertIn("not owned by uid", second.stderr)

        mirror.parent.chmod(0o755)
        mirror.chmod(0o777)
        third = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertNotEqual(third.returncode, 0)
        self.assertIn("not owned by uid", third.stderr)

    def test_unsync_sweeps_clean_patterns_through_symlinked_dirs(self) -> None:
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        # Artifacts a build wrote into the real tree through the symlinked
        # object directories: kbuild's own clean runs `find .` from the mirror
        # and does not descend into symlinks, so unsync must sweep them.
        nvidia = real / "nvidia"
        for name in ("nvidia_rs.o", "nvidia_rs.mod.S", "nvidia_rs.ko", ".nvidia_rs.o.cmd"):
            (nvidia / name).write_text("artifact\n")
        (nvidia / "pci_driver.c").write_text("/* source, must survive */\n")

        unsynced = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(unsynced.returncode, 0, unsynced.stderr)
        for name in ("nvidia_rs.o", "nvidia_rs.mod.S", "nvidia_rs.ko", ".nvidia_rs.o.cmd"):
            self.assertFalse((nvidia / name).exists(), f"{name} survived the sweep")
        self.assertTrue((nvidia / "pci_driver.c").is_file())

    def test_sync_accepts_a_relative_real_dir(self):
        # sync uses $real from inside the mirror's directory (the collision
        # guard and the copy subshell both run there): a relative real must
        # be anchored first, or the guard checks the mirror's own subtree
        # and the manifest append targets a path that does not exist inside
        # the mirror.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "Module.symvers").write_text("0x1\tsym\tEXPORT\t\n")
        synced = self.run_script(
            "sync", str(mirror), "space repo/kernel-open", cwd=str(self.tmp)
        )
        self.assertEqual(synced.returncode, 0, synced.stderr)
        self.assertTrue((real / "uvm_bridge" / "Module.symvers").is_file())
        self.assertTrue((real / ".kbuild-sync-manifest").is_file())

    def test_sync_does_not_create_directories_outside_the_real_tree(self):
        # The containment check must run BEFORE mkdir -p: a redirected
        # parent would otherwise get its missing subdirectory created
        # outside the tree even though the publication is refused.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "sub").mkdir()
        (mirror / "uvm_bridge" / "sub" / "Module.symvers").write_text("artifact\n")
        outside = self.tmp / "redirected-parent"
        outside.mkdir()
        shutil.rmtree(real / "uvm_bridge")
        (real / "uvm_bridge").symlink_to(outside)

        synced = self.run_script("sync", str(mirror), str(real))
        self.assertNotEqual(synced.returncode, 0)
        self.assertIn("outside the real tree", synced.stderr)
        self.assertEqual(list(outside.iterdir()), [])

    def test_unsync_keeps_the_manifest_when_the_ledger_cannot_be_published(self):
        # The ledger must be published BEFORE the manifest is removed, and
        # atomically: a failed publication after the manifest was gone would
        # leave the sweep with no verdict to restore, and a direct redirect
        # would truncate the previous ledger before failing. A persist path
        # that is a directory makes the staged rename fail for every uid.
        repo = self.make_repo(self.tmp, "space repo")
        real = repo / "kernel-open"
        artifact = real / "uvm_bridge" / "nvidia_rs_uvm_bridge.ko"
        artifact.write_text("user-authored replacement\n")

        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)
        # Recorded only now: mirror does not link a recorded path.
        (real / ".kbuild-sync-manifest").write_text(
            "0\tuvm_bridge/nvidia_rs_uvm_bridge.ko\n"
        )

        (real / ".kbuild-unsync-keep").mkdir()
        failed = self.run_script("unsync", str(mirror), str(real))
        self.assertNotEqual(failed.returncode, 0)
        # The manifest survives for a retry, and the replacement was not
        # swept: the sweep runs only after the ledger is published.
        self.assertTrue((real / ".kbuild-sync-manifest").is_file())
        self.assertEqual(artifact.read_text(), "user-authored replacement\n")

        (real / ".kbuild-unsync-keep").rmdir()
        ok = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(ok.returncode, 0, ok.stderr)
        self.assertEqual(artifact.read_text(), "user-authored replacement\n")
        self.assertFalse((real / ".kbuild-sync-manifest").exists())
        self.assertTrue((real / ".kbuild-unsync-keep").is_file())

    def test_unsync_sweep_spares_files_behind_a_symlinked_directory(self):
        # find -L descends through symlinked ANCESTOR directories, so a
        # matched path can be a plain file living outside both trees. The
        # sweep must decide on every resolved target, not only on matches
        # that are links themselves: a directory link into a scratch space
        # hides regular files there, while the mirror's own artifacts must
        # still be removed.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        scratch = self.tmp / "scratch"
        scratch.mkdir()
        (scratch / "shared.o").write_text("owned by someone else\n")
        (mirror / "nvidia").unlink()
        (mirror / "nvidia").symlink_to(scratch, target_is_directory=True)
        # A mirror-native artifact: a regular file in a bridge directory.
        native = mirror / "uvm_bridge" / "nvidia_rs_uvm_bridge.mod"
        native.write_text("mirror artifact\n")

        unsynced = self.run_script("unsync", str(mirror), str(repo / "kernel-open"))
        self.assertEqual(unsynced.returncode, 0, unsynced.stderr)
        self.assertEqual((scratch / "shared.o").read_text(), "owned by someone else\n")
        self.assertFalse(native.exists())

    def test_unsync_leaves_a_recorded_artifact_whose_parent_was_redirected(self):
        # A matching digest does not prove the recorded path is still the
        # synced file: the parent may have been redirected since the sync,
        # and rm follows a symlinked parent into a file outside the real
        # tree. Module.symvers is not a sweep pattern, so only the manifest
        # loop can reach it -- the containment guard must live there.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "Module.symvers").write_text("0x1\tsym\tEXPORT\t\n")
        synced = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(synced.returncode, 0, synced.stderr)

        # Redirect the artifact's whole parent out of the tree after the
        # sync: the recorded path still resolves, with the same digest.
        outside = self.tmp / "redirected-tree"
        outside.mkdir()
        shutil.move(str(real / "uvm_bridge"), str(outside / "uvm_bridge"))
        (real / "uvm_bridge").symlink_to(outside / "uvm_bridge", target_is_directory=True)

        unsynced = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(unsynced.returncode, 0, unsynced.stderr)
        self.assertIn("resolves outside the real tree", unsynced.stderr)
        self.assertEqual(
            (outside / "uvm_bridge" / "Module.symvers").read_text(),
            "0x1\tsym\tEXPORT\t\n",
        )
        self.assertFalse((real / ".kbuild-sync-manifest").exists())

    def test_sync_stages_copies_in_a_private_directory(self):
        # The staged copy used to sit beside its destination under a
        # guessable "<artifact>.tmp.<pid>" name: in a group-writable output
        # directory another local account could plant a symlink at that name
        # and cp would write through it into a target outside the checkout
        # before the rename ever ran. Staging now happens in an mktemp'd
        # 0700 directory under a random name that cannot be planted through,
        # so reopening the staged pathname at cp time cannot reach a file
        # another account controls. A cp shim records each staged
        # destination's directory and mode at copy time.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "Module.symvers").write_text("0x1\tsym\tEXPORT\t\n")

        stage_log = self.tmp / "stage.log"
        shim_dir = self.tmp / "stage-cp-shim"
        shim_dir.mkdir()
        shim = shim_dir / "cp"
        shim.write_text(
            "#!/bin/sh\n"
            'd=${4%/*}\n'
            f'printf "%s\\n" "$d" >> "{stage_log}"\n'
            f'printf "%s\\n" "$(stat -c %a -- "$d" 2>/dev/null)" >> "{stage_log}"\n'
            f'exec "{shutil.which("cp")}" "$@"\n'
        )
        shim.chmod(0o755)

        synced = self.run_script("sync", str(mirror), str(real), path=str(shim_dir))
        self.assertEqual(synced.returncode, 0, synced.stderr)
        entries = stage_log.read_text().splitlines()
        self.assertTrue(entries, "the cp shim never ran")
        self.assertEqual(len(entries) % 2, 0)
        for directory, mode in zip(entries[0::2], entries[1::2]):
            self.assertEqual(mode, "700", f"staging directory {directory} is not private")
            self.assertEqual(str(Path(directory).parent), str(real))
            self.assertTrue(
                Path(directory).name.startswith(".kbuild-sync-stage."),
                f"unexpected staging directory {directory}",
            )
        # The batch removed its staging directory on the way out.
        self.assertEqual(
            [p.name for p in real.iterdir() if p.name.startswith(".kbuild-sync-stage.")],
            [],
        )

    def test_a_failed_publication_does_not_record_ownership(self):
        # A ledger entry recorded before the copy would survive a failed
        # publication, and the collision guard reads "recorded" as
        # ownership: the next sync would then overwrite whatever a user
        # placed at that path for recovery in the meantime, and unsync
        # would later remove the replacement. The entry is recorded only
        # after the rename, so the failed run leaves the path unrecorded
        # and the next sync still refuses it as a collision.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "Module.symvers").write_text("mirror artifact\n")

        shim_dir = self.tmp / "failing-cp-shim"
        shim_dir.mkdir()
        shim = shim_dir / "cp"
        shim.write_text(
            "#!/bin/sh\n"
            f'"{shutil.which("cp")}" "$@"\n'
            "rc=$?\n"
            'for a in "$@"; do\n'
            "    case $a in\n"
            "    *Module.symvers*) rc=1 ;;\n"
            "    esac\n"
            "done\n"
            "exit $rc\n"
        )
        shim.chmod(0o755)

        failed = self.run_script("sync", str(mirror), str(real), path=str(shim_dir))
        self.assertNotEqual(failed.returncode, 0)

        # User recovery places a file at the path the failed run touched.
        (real / "uvm_bridge" / "Module.symvers").write_text("user recovery\n")
        refused = self.run_script("sync", str(mirror), str(real))
        self.assertNotEqual(refused.returncode, 0)
        self.assertIn("collide", refused.stderr)
        self.assertEqual(
            (real / "uvm_bridge" / "Module.symvers").read_text(), "user recovery\n"
        )

    def test_unsync_preserves_a_recorded_path_replaced_by_a_dangling_symlink(self):
        # -e alone is false for a dangling symlink, so the recorded path
        # skipped both the digest and the containment check and the
        # unconditional removal deleted the user's replacement link. The
        # link now counts as present: its unreadable content fails the
        # digest check and it is spared like any replacement.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "Module.symvers").write_text("0x1\tsym\tEXPORT\t\n")
        synced = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(synced.returncode, 0, synced.stderr)

        # The user deletes the artifact and leaves a dangling link behind.
        (real / "uvm_bridge" / "Module.symvers").unlink()
        (real / "uvm_bridge" / "Module.symvers").symlink_to(self.tmp / "not-yet")

        unsynced = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(unsynced.returncode, 0, unsynced.stderr)
        self.assertIn("no longer matches", unsynced.stderr)
        self.assertTrue((real / "uvm_bridge" / "Module.symvers").is_symlink())
        self.assertFalse((real / ".kbuild-sync-manifest").exists())

    def test_unsync_spares_a_recorded_path_replaced_by_a_fifo(self):
        # Opening a FIFO without a writer blocks, so the cleanup must check
        # the file type before it reads the content. run_script's timeout
        # turns a hang into a failure.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "Module.symvers").write_text("0x1\tsym\tEXPORT\t\n")
        synced = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(synced.returncode, 0, synced.stderr)

        published = real / "uvm_bridge" / "Module.symvers"
        published.unlink()
        os.mkfifo(published)

        unsynced = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(unsynced.returncode, 0, unsynced.stderr)
        self.assertIn("no longer matches", unsynced.stderr)
        self.assertTrue(published.is_fifo())
        self.assertFalse((real / ".kbuild-sync-manifest").exists())

    def test_unsync_does_not_prune_a_directory_outside_the_real_tree(self):
        # The parent-directory rmdir ran even when the recorded file was
        # absent: under a redirected ancestor, a missing file skipped the
        # containment check and the rmdir still removed an empty directory
        # outside the real tree. The prune now follows an actual removal,
        # whose resolved path the containment check already placed inside.
        repo = self.make_repo(self.tmp, "space repo")
        real = repo / "kernel-open"
        (real / ".kbuild-sync-manifest").write_text(
            "0\tuvm_bridge/deep/Module.symvers\n"
        )
        outside = self.tmp / "redirected-prune"
        (outside / "deep").mkdir(parents=True)
        shutil.rmtree(real / "uvm_bridge")
        (real / "uvm_bridge").symlink_to(outside, target_is_directory=True)

        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        unsynced = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(unsynced.returncode, 0, unsynced.stderr)
        # The empty directory outside the tree survives the cleanup.
        self.assertTrue((outside / "deep").is_dir())
        self.assertFalse((real / ".kbuild-sync-manifest").exists())

    def test_sync_records_an_artifact_when_a_signal_interrupts_publication(self):
        # A signal landing between the rename and the manifest append used
        # to end the batch where it landed: the published file was left
        # unrecorded -- a collision the next sync refuses and unsync
        # cannot remove through the manifest. The trap now defers to the
        # artifact boundary, so the interrupted run still records the file
        # it published and fails the batch.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "Module.symvers").write_text("artifact\n")

        shim_dir = self.tmp / "mv-shim"
        shim_dir.mkdir()
        shim = shim_dir / "mv"
        shim.write_text(
            "#!/bin/sh\n"
            'kill -TERM "$PPID"\n'
            f'exec "{shutil.which("mv")}" "$@"\n'
        )
        shim.chmod(0o755)

        synced = self.run_script("sync", str(mirror), str(real), path=str(shim_dir))
        self.assertNotEqual(synced.returncode, 0)
        self.assertEqual(
            (real / "uvm_bridge" / "Module.symvers").read_text(), "artifact\n"
        )
        recorded = (real / ".kbuild-sync-manifest").read_text()
        self.assertIn("uvm_bridge/Module.symvers", recorded)

    def test_unsync_removes_the_keep_directory_when_the_ledger_staging_fails(self):
        # Under set -e the bare persist_tmp=$(mktemp ...) assignment ended
        # the script when mktemp failed, before the failure branch could
        # remove the private keep directory: a 0700 directory leaked under
        # TMPDIR on every allocation failure. The assignment now sits
        # inside the condition, so the branch runs and cleans up.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "Module.symvers").write_text("mirror artifact\n")
        synced = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(synced.returncode, 0, synced.stderr)
        # A replacement gives the run a keep verdict to persist.
        (real / "uvm_bridge" / "Module.symvers").write_text("user replacement\n")

        shim_dir = self.tmp / "mktemp-shim"
        shim_dir.mkdir()
        shim = shim_dir / "mktemp"
        shim.write_text(
            "#!/bin/sh\n"
            'if [ "$1" = "-d" ]; then\n'
            f'    exec "{shutil.which("mktemp")}" "$@"\n'
            "fi\n"
            "exit 1\n"
        )
        shim.chmod(0o755)

        unsynced = self.run_script("unsync", str(mirror), str(real), path=str(shim_dir))
        self.assertNotEqual(unsynced.returncode, 0)
        self.assertIn("failed to publish", unsynced.stderr)
        self.assertTrue((real / ".kbuild-sync-manifest").exists())
        self.assertEqual(
            list(self.tmpdir.glob("kbuild-unsync-keep.*")), [],
            "the failed run leaked its keep directory",
        )

    def test_scoped_sync_publishes_only_its_own_subdirectory(self) -> None:
        # The bridge targets name their subdirectory: under make -j the two
        # bridges' syncs run concurrently, and each must publish its own
        # outputs only -- the merge-base property, where a bridge recipe
        # copies its outputs and not the peer's.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script(
            "mirror", str(repo / "kernel-open"), "uvm_bridge", "modeset_bridge"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "Module.symvers").write_text("uvm artifact\n")
        (mirror / "modeset_bridge" / "Module.symvers").write_text("modeset artifact\n")

        synced = self.run_script("sync", str(mirror), str(real), "uvm_bridge")
        self.assertEqual(synced.returncode, 0, synced.stderr)
        self.assertEqual(
            (real / "uvm_bridge" / "Module.symvers").read_text(), "uvm artifact\n"
        )
        self.assertFalse(
            (real / "modeset_bridge" / "Module.symvers").exists(),
            "the scoped sync published the peer bridge's outputs",
        )
        recorded = (real / ".kbuild-sync-manifest").read_text()
        self.assertIn("uvm_bridge/Module.symvers", recorded)
        self.assertNotIn("modeset_bridge/Module.symvers", recorded)

        # A scope that names no directory in the mirror is a caller error,
        # not a silent fall back to the whole mirror.
        missing = self.run_script("sync", str(mirror), str(real), "no_such_bridge")
        self.assertNotEqual(missing.returncode, 0)
        self.assertIn("no directory", missing.stderr)

    def test_scoped_sync_ignores_a_peer_file_published_midflight(self) -> None:
        # make -j runs the two bridges' syncs concurrently: the peer's sync
        # can publish a file into the mirror's tree before this sync's scan
        # has recorded anything about it. The unscoped scan reads the
        # published file as an unrecorded collision and fails the build;
        # the scoped sync never scans the peer's subtree.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script(
            "mirror", str(repo / "kernel-open"), "uvm_bridge", "modeset_bridge"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "modeset_bridge" / "Module.symvers").write_text("modeset artifact\n")
        # The peer's artifact, which the peer's sync has already published
        # into the real tree but not yet recorded: an unscoped scan of this
        # mirror still sees the peer's source file and reads the published
        # destination as an unrecorded collision.
        (mirror / "uvm_bridge" / "Module.symvers").write_text("peer artifact\n")
        (real / "uvm_bridge" / "Module.symvers").write_text("peer publication\n")

        synced = self.run_script("sync", str(mirror), str(real), "modeset_bridge")
        self.assertEqual(synced.returncode, 0, synced.stderr)
        self.assertEqual(
            (real / "modeset_bridge" / "Module.symvers").read_text(),
            "modeset artifact\n",
        )
        self.assertEqual(
            (real / "uvm_bridge" / "Module.symvers").read_text(), "peer publication\n"
        )
        recorded = (real / ".kbuild-sync-manifest").read_text()
        self.assertIn("modeset_bridge/Module.symvers", recorded)
        self.assertNotIn("uvm_bridge/Module.symvers", recorded)

    def test_main_sync_leaves_the_bridge_directories_alone(self) -> None:
        # The modules target syncs everything but the bridges. A bridge
        # output the user replaced must not fail that sync, and the bridge
        # files must be neither copied nor recorded by it.
        recipe = [
            line for line in (ROOT / "Makefile").read_text().splitlines()
            if 'kbuild_m.sh" sync' in line and "--exclude" in line
        ]
        self.assertEqual(len(recipe), 1)
        exclude = recipe[0].split('"$(ROOT)/kernel-open" ', 1)[1].split()
        self.assertEqual(exclude, ["--exclude", "uvm_bridge", "modeset_bridge"])

        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script(
            "mirror", str(repo / "kernel-open"), "uvm_bridge", "modeset_bridge"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        bridge_output = real / "uvm_bridge" / "Module.symvers"
        (mirror / "uvm_bridge" / "Module.symvers").write_text("uvm artifact\n")
        synced = self.run_script("sync", str(mirror), str(real), "uvm_bridge")
        self.assertEqual(synced.returncode, 0, synced.stderr)
        bridge_output.write_text("user replacement\n")

        (mirror / "modeset_bridge" / "Module.symvers").write_text("modeset artifact\n")
        (mirror / "Module.symvers").write_text("main artifact\n")
        synced = self.run_script("sync", str(mirror), str(real), *exclude)
        self.assertEqual(synced.returncode, 0, synced.stderr)
        self.assertEqual((real / "Module.symvers").read_text(), "main artifact\n")
        self.assertEqual(bridge_output.read_text(), "user replacement\n")
        self.assertFalse((real / "modeset_bridge" / "Module.symvers").exists())
        recorded = (real / ".kbuild-sync-manifest").read_text()
        self.assertIn("\tModule.symvers\n", recorded)
        self.assertNotIn("modeset_bridge/", recorded)

    def test_sync_does_not_publish_an_artifact_it_could_not_checksum(self) -> None:
        # The digest is the artifact's identity in the manifest. An
        # unreadable artifact published under an empty digest would be
        # classified as a user replacement by the next unsync, which
        # would strand it and drop its manifest entry: the checksum is a
        # publication prerequisite, and a failure fails the batch.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        real = repo / "kernel-open"
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "Module.symvers").write_text("0x1\tsym\tEXPORT\t\n")

        shim_dir = self.tmp / "cksum-shim"
        shim_dir.mkdir()
        shim = shim_dir / "cksum"
        shim.write_text("#!/bin/sh\nexit 1\n")
        shim.chmod(0o755)

        synced = self.run_script("sync", str(mirror), str(real), path=str(shim_dir))
        self.assertNotEqual(synced.returncode, 0)
        self.assertIn("could not checksum", synced.stderr)
        self.assertFalse((real / "uvm_bridge" / "Module.symvers").exists())
        manifest = real / ".kbuild-sync-manifest"
        recorded = manifest.read_text() if manifest.is_file() else ""
        self.assertNotIn("Module.symvers", recorded)

    def test_unsync_ledger_survives_a_moved_checkout(self) -> None:
        # The keep ledger persists the verdicts a sweep must spare. Stored
        # absolute, a checkout that moved between the run that wrote the
        # ledger and the next one orphans the entries: the refreshed mirror
        # links the replacement at its new path, no entry matches it, and
        # the sweep deletes the very replacement the ledger exists to
        # protect. Stored relative to the real tree, the load rebuilds
        # every entry against wherever the checkout lives now.
        repo = self.make_repo(self.tmp, "space repo")
        real = repo / "kernel-open"
        artifact = real / "uvm_bridge" / "nvidia_rs_uvm_bridge.ko"
        first_mirror = self.run_script("mirror", str(real), "uvm_bridge")
        self.assertEqual(first_mirror.returncode, 0, first_mirror.stderr)
        mirror = Path(first_mirror.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        (mirror / "uvm_bridge" / "nvidia_rs_uvm_bridge.ko").write_text("build output\n")
        synced = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(synced.returncode, 0, synced.stderr)

        artifact.write_text("user-authored replacement\n")
        first = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(first.returncode, 0, first.stderr)
        persist = real / ".kbuild-unsync-keep"
        self.assertTrue(persist.is_file())
        self.assertEqual(
            persist.read_text().splitlines(), ["uvm_bridge/nvidia_rs_uvm_bridge.ko"],
            "the ledger entry is not stored relative to the real tree",
        )

        # The checkout moves and the mirror is refreshed from the new
        # location before the next cleanup.
        moved = self.tmp / "space repo moved"
        shutil.move(str(repo), str(moved))
        moved_real = moved / "kernel-open"
        rebuilt = self.run_script("mirror", str(moved_real), "uvm_bridge")
        self.assertEqual(rebuilt.returncode, 0, rebuilt.stderr)
        mirror = Path(rebuilt.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        second = self.run_script("unsync", str(mirror), str(moved_real))
        self.assertEqual(second.returncode, 0, second.stderr)
        self.assertEqual(
            (moved_real / "uvm_bridge" / "nvidia_rs_uvm_bridge.ko").read_text(),
            "user-authored replacement\n",
            "the moved checkout's replacement was swept",
        )

    def test_unsync_sweep_spares_a_checkout_symlinks_target(self) -> None:
        # A checkout can carry a symlink named like a build artifact that
        # points at a source file inside the real tree (shared.o ->
        # pci_driver.c). find -L follows the mirror's link into the real
        # tree and the resolved target passes the containment check, so
        # removing the target would delete the source. The match whose
        # real-tree counterpart is itself a symlink is skipped.
        repo = self.make_repo(self.tmp, "space repo")
        nvidia = repo / "kernel-open" / "nvidia"
        (nvidia / "shared.o").symlink_to(nvidia / "pci_driver.c")

        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)
        self.assertTrue((mirror / "nvidia" / "shared.o").exists())

        unsynced = self.run_script("unsync", str(mirror), str(repo / "kernel-open"))
        self.assertEqual(unsynced.returncode, 0, unsynced.stderr)
        self.assertTrue(
            (nvidia / "pci_driver.c").is_file(),
            "the sweep deleted the symlink's target, a tracked source",
        )
        self.assertTrue((nvidia / "shared.o").is_symlink())

    def test_unsync_fails_when_the_clean_sweep_does_not_complete(self) -> None:
        # The sweep is best effort per file but the batch status is not:
        # a failed removal leaves artifacts the user believes were cleaned,
        # so the run must fail and say so. An rm shim that fails on the
        # one sweep target exercises this as root too.
        repo = self.make_repo(self.tmp, "space repo")
        (repo / "kernel-open" / "nvidia_rs.ko").write_text("artifact\n")
        result = self.run_script("mirror", str(repo / "kernel-open"), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)

        shim_dir = self.tmp / "rm-shim"
        shim_dir.mkdir()
        shim = shim_dir / "rm"
        shim.write_text(
            "#!/bin/sh\n"
            'for a in "$@"; do\n'
            "    case $a in\n"
            "    *nvidia_rs.ko) exit 1 ;;\n"
            "    esac\n"
            "done\n"
            f'exec "{shutil.which("rm")}" "$@"\n'
        )
        shim.chmod(0o755)

        unsynced = self.run_script(
            "unsync", str(mirror), str(repo / "kernel-open"), path=str(shim_dir)
        )
        self.assertNotEqual(unsynced.returncode, 0)
        self.assertIn("did not complete", unsynced.stderr)
        self.assertTrue((repo / "kernel-open" / "nvidia_rs.ko").is_file())

    def test_usage_error_exits_2(self) -> None:
        result = self.run_script()
        self.assertEqual(result.returncode, 2)
        self.assertIn("usage", result.stderr)

    def test_a_fresh_tmpdir_is_created_private_and_used(self) -> None:
        # safe_tmp_base creates a missing TMPDIR itself; a default mkdir
        # under umask 0002 yields 0775 and the ancestor walk would then
        # refuse the base this invocation just created, silently discarding
        # the TMPDIR in favour of /tmp. The shim forces umask 0002 so the
        # test is deterministic on any host.
        shim_dir = self.tmp / "umask-shim"
        shim_dir.mkdir()
        shim = shim_dir / "sh"
        shim.write_text('#!/bin/sh\numask 0002\nexec /bin/sh "$@"\n')
        shim.chmod(0o755)
        repo = self.make_repo(self.tmp, "fresh tmp repo")
        fresh = self.tmp / "fresh-tmpdir"
        self.assertFalse(fresh.exists())
        result = self.run_script(
            "mirror", str(repo / "kernel-open"), "uvm_bridge", "modeset_bridge",
            tmpdir=str(fresh), path=str(shim_dir),
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)
        self.assertTrue(str(mirror).startswith(str(fresh) + os.sep),
                        f"mirror escaped the fresh TMPDIR: {mirror}")
        self.assertEqual(oct(fresh.stat().st_mode & 0o777), "0o700")

    def test_mirror_trailing_slash_matches_the_plain_path(self) -> None:
        # abs_path passes an absolute value through unchanged, so "dir/"
        # would cksum to a SECOND mirror of the same directory and split
        # kbuild's .cmd state across both.
        repo = self.make_repo(self.tmp, "slash repo")
        plain = self.run_script(
            "mirror", str(repo / "kernel-open"), "uvm_bridge", "modeset_bridge"
        )
        slashed = self.run_script(
            "mirror", str(repo / "kernel-open") + "/", "uvm_bridge", "modeset_bridge"
        )
        self.assertEqual(plain.returncode, 0, plain.stderr)
        self.assertEqual(slashed.returncode, 0, slashed.stderr)
        mirror = Path(plain.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)
        self.assertEqual(slashed.stdout.strip(), plain.stdout.strip())

    def test_unsync_uses_the_latest_manifest_record(self) -> None:
        # sync appends one record per publication; the LAST is a path's
        # current identity (the same last-wins rule sync's overwrite guard
        # applies). A file restored to an OLDER artifact's content matches
        # the obsolete record too -- unsync must not delete it on that
        # strength while the latest record calls it a replacement.
        repo = self.make_repo(self.tmp, "latest repo")
        result = self.run_script(
            "mirror", str(repo / "kernel-open"), "uvm_bridge", "modeset_bridge"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)
        real = repo / "kernel-open"
        artifact = mirror / "uvm_bridge" / "Module.symvers"
        published = real / "uvm_bridge" / "Module.symvers"

        artifact.write_text("build-v1\n")
        done = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(done.returncode, 0, done.stderr)
        artifact.write_text("build-v2\n")
        done = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(published.read_text(), "build-v2\n")
        # Two records for the path now.
        self.assertEqual(len((real / ".kbuild-sync-manifest").read_text().splitlines()), 2)

        # The user restores the v1 content: a replacement by the latest
        # record's standard, spared by the sweep as well.
        published.write_text("build-v1\n")
        done = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertTrue(published.is_file(), "the obsolete record deleted a replacement")
        self.assertEqual(published.read_text(), "build-v1\n")

    def test_a_failed_manifest_append_leaves_no_fragment(self) -> None:
        # A write crossing RLIMIT_FSIZE would kill the batch shell (XFSZ)
        # or fail mid-record, leaving an unterminated line the NEXT append
        # welds onto. The batch traps XFSZ and cuts the file back to its
        # pre-append size, so the retry starts from a clean ledger.
        shim_dir = self.tmp / "fsize-shim"
        shim_dir.mkdir()
        shim = shim_dir / "sh"
        shim.write_text('#!/bin/sh\nulimit -f 1\nexec /bin/sh "$@"\n')
        shim.chmod(0o755)
        repo = self.make_repo(self.tmp, "fsize repo")
        result = self.run_script(
            "mirror", str(repo / "kernel-open"), "uvm_bridge", "modeset_bridge"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)
        real = repo / "kernel-open"
        manifest = real / ".kbuild-sync-manifest"
        # Pre-fill the manifest to 480 bytes with one complete record, so
        # the ~475-byte record of the long-named artifact crosses the
        # 512-byte limit partway through.
        manifest.write_text("9999\t" + "q" * 474 + "\n")
        # Split across directories: no single component may exceed NAME_MAX.
        long_rel = "uvm_bridge/" + "/".join(["n" * 140] * 3) + "/nnnn.o"
        (mirror / long_rel).parent.mkdir(parents=True)
        (mirror / long_rel).write_text("art\n")

        limited = self.run_script(
            "sync", str(mirror), str(real), path=str(shim_dir)
        )
        self.assertNotEqual(limited.returncode, 0, limited.stdout)
        self.assertEqual(manifest.stat().st_size, 480,
                         "a fragment survived the failed append")
        self.assertFalse((real / long_rel).exists())

        # Without the limit the retry publishes and records exactly once.
        done = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(done.returncode, 0, done.stderr)
        records = manifest.read_text().splitlines()
        self.assertEqual(sum(1 for r in records if r.endswith("\t" + long_rel)), 1)
        self.assertTrue((real / long_rel).is_file())
        done = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertFalse((real / long_rel).exists())

    def test_unsync_fails_when_the_manifest_reduction_fails(self) -> None:
        # The last-record reduction feeds the manifest loop; a pipeline
        # would hide an awk failure -- an unreadable manifest would feed
        # the loop nothing, the run would proceed with an empty keep list
        # and the sweep would delete the very replacement the loop spares.
        # The reduction's status is checked, and the cleanup state stays.
        repo = self.make_repo(self.tmp, "reduce repo")
        result = self.run_script(
            "mirror", str(repo / "kernel-open"), "uvm_bridge", "modeset_bridge"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)
        real = repo / "kernel-open"
        artifact = mirror / "uvm_bridge" / "Module.symvers"
        published = real / "uvm_bridge" / "Module.symvers"

        artifact.write_text("build-v1\n")
        done = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(done.returncode, 0, done.stderr)
        published.write_text("user-content\n")

        shim_dir = self.tmp / "awk-shim"
        shim_dir.mkdir()
        shim = shim_dir / "awk"
        shim.write_text("#!/bin/sh\nexit 2\n")
        shim.chmod(0o755)
        failed = self.run_script(
            "unsync", str(mirror), str(real), path=str(shim_dir)
        )
        self.assertNotEqual(failed.returncode, 0)
        self.assertIn("could not reduce", failed.stderr)
        self.assertTrue((real / ".kbuild-sync-manifest").is_file(),
                        "the manifest went with the failed reduction")
        self.assertEqual(published.read_text(), "user-content\n",
                         "the sweep deleted the replacement the loop should spare")

    def test_a_colon_or_percent_in_tmpdir_falls_back_to_tmp(self) -> None:
        # kbuild rejects ':' and '%' in M= as well as whitespace, and the
        # mirror path is built from the resolved TMPDIR base: a base holding
        # either character must fall back to /tmp like a spaced one, or the
        # returned M= path violates the documented kernel contract.
        repo = self.make_repo(self.tmp, "colon repo")
        for name in ("tmp:dir", "tmp%dir"):
            base = self.tmp / name
            base.mkdir()
            base.chmod(0o700)
            result = self.run_script(
                "mirror", str(repo / "kernel-open"), "uvm_bridge", "modeset_bridge",
                tmpdir=str(base),
            )
            self.assertEqual(result.returncode, 0, result.stderr)
            mirror = Path(result.stdout.strip())
            self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)
            self.assertFalse(str(mirror).startswith(str(base) + os.sep))
            self.assertEqual(mirror.parent.parent, Path("/tmp"))

    def test_sync_and_unsync_refuse_a_symlinked_manifest(self) -> None:
        # The manifest is the ledger sync appends to and unsync removes by
        # path. A symlink there would send the touch and the >> appends
        # through a target the checkout does not own, writing artifact
        # records into a user file -- and would let that target drive what
        # unsync removes. Both modes refuse it before any write.
        repo = self.make_repo(self.tmp, "plain repo")
        real = repo / "kernel-open"
        mirror = self.tmp / "manifest-mirror"
        (mirror / "uvm_bridge").mkdir(parents=True)
        (mirror / "uvm_bridge" / "Module.symvers").write_text("symvers\n")
        outside = self.tmp / "outside.txt"
        outside.write_text("user file\n")
        (real / ".kbuild-sync-manifest").symlink_to(outside)

        synced = self.run_script("sync", str(mirror), str(real))
        self.assertNotEqual(synced.returncode, 0)
        self.assertIn("not a regular file", synced.stderr)
        self.assertEqual(outside.read_text(), "user file\n")
        self.assertFalse(
            any(p.name.startswith(".kbuild-sync-stage.") for p in real.iterdir())
        )

        unsynced = self.run_script("unsync", str(mirror), str(real))
        self.assertNotEqual(unsynced.returncode, 0)
        self.assertIn("not a regular file", unsynced.stderr)
        self.assertEqual(outside.read_text(), "user file\n")

    def test_sync_refuses_a_recorded_artifact_the_user_replaced(self) -> None:
        # The collision guard admits an existing regular destination because
        # the manifest records it, but the record can predate a user
        # replacement. Overwriting it silently would destroy what unsync
        # spares -- the two commands must agree: sync refuses the file while
        # its content no longer matches the recorded digest, and publishes
        # again once it does.
        repo = self.make_repo(self.tmp, "space repo")
        result = self.run_script(
            "mirror", str(repo / "kernel-open"), "uvm_bridge", "modeset_bridge"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)
        real = repo / "kernel-open"

        artifact = mirror / "uvm_bridge" / "Module.symvers"
        artifact.write_text("build-v1\n")
        done = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(done.returncode, 0, done.stderr)
        published = real / "uvm_bridge" / "Module.symvers"
        self.assertEqual(published.read_text(), "build-v1\n")

        # A rebuild lands in the mirror while the user holds a replaced copy
        # in the checkout: the batch fails and the replacement survives.
        artifact.write_text("build-v2\n")
        published.write_text("user-content\n")
        done = self.run_script("sync", str(mirror), str(real))
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("no longer matches its recorded artifact", done.stderr)
        self.assertEqual(published.read_text(), "user-content\n")

        # Restored to the recorded content, the sync proceeds and publishes
        # the rebuild.
        published.write_text("build-v1\n")
        done = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(published.read_text(), "build-v2\n")

    def test_unsync_removes_a_preexisting_module_symvers_behind_a_mirror_link(self) -> None:
        # A checkout built before it moved to a spaced path carries a real
        # Module.symvers; the mirror represents it as a link, sync never
        # records the link (find -type f), and kbuild's clean unlinking the
        # mirror's copy leaves the real file behind. The sweep's patterns
        # must cover it, with the existing guards intact.
        repo = self.make_repo(self.tmp, "moved repo")
        real = repo / "kernel-open"
        (real / "Module.symvers").write_text("0x1234\tnvidia\tEXPORT_SYMBOL\n")
        result = self.run_script(
            "mirror", str(real), "uvm_bridge", "modeset_bridge"
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)
        self.assertTrue((mirror / "Module.symvers").is_symlink())

        done = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertFalse((real / "Module.symvers").exists())

        # Control: the checkout's own artifact-named symlink is preserved --
        # the sweep resolves the mirror's link to it and spares the target.
        target = real / "nvidia" / "pci_driver.c"
        (real / "Module.symvers").symlink_to(target)
        done = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertTrue((real / "Module.symvers").is_symlink())
        self.assertTrue(target.is_file())

    def test_a_recreated_mirror_does_not_link_recorded_artifacts(self) -> None:
        # The mirror lives under a temporary directory and can vanish between
        # two builds while the synced artifacts stay in the checkout. Links to
        # them would let the second build write through into the real files:
        # their recorded digests go stale, sync skips the links and unsync
        # keeps the files as user replacements.
        repo = self.make_repo(self.tmp, "space repo")
        real = repo / "kernel-open"
        artifacts = ("Module.symvers", "uvm_bridge/Module.symvers")

        def build(content: str) -> Path:
            result = self.run_script("mirror", str(real), "uvm_bridge", "modeset_bridge")
            self.assertEqual(result.returncode, 0, result.stderr)
            mirror = Path(result.stdout.strip())
            self.addCleanup(shutil.rmtree, mirror.parent, ignore_errors=True)
            for name in artifacts:
                self.assertFalse((mirror / name).is_symlink(), name)
                (mirror / name).write_text(content)
            return mirror

        mirror = build("build-v1\n")
        synced = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(synced.returncode, 0, synced.stderr)
        shutil.rmtree(mirror.parent)

        mirror = build("build-v2\n")
        # The sources are linked as before; the second build has not touched
        # the published copies.
        self.assertTrue((mirror / "Kbuild").is_symlink())
        self.assertTrue((mirror / "uvm_bridge" / "Kbuild").is_symlink())
        for name in artifacts:
            self.assertEqual((real / name).read_text(), "build-v1\n")

        synced = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(synced.returncode, 0, synced.stderr)
        for name in artifacts:
            self.assertEqual((real / name).read_text(), "build-v2\n")

        unsynced = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(unsynced.returncode, 0, unsynced.stderr)
        for name in artifacts:
            self.assertFalse((real / name).exists(), f"{name} survived unsync")

    def test_recreated_mirror_excludes_replacements_kept_by_unsync(self):
        real = self.make_repo(self.tmp, "space repo") / "kernel-open"
        names = ("Module.symvers", "uvm_bridge/Module.symvers")
        result = self.run_script("mirror", str(real), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        for name in names:
            (mirror / name).write_text("build\n")
        done = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(done.returncode, 0, done.stderr)
        for name in names:
            (real / name).write_text("replacement\n")
        done = self.run_script("unsync", str(mirror), str(real))
        self.assertEqual(done.returncode, 0, done.stderr)
        shutil.rmtree(mirror.parent)

        result = self.run_script("mirror", str(real), "uvm_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        self.assertFalse((mirror / ".kbuild-sync-manifest").exists())
        for name in names:
            self.assertFalse((mirror / name).is_symlink(), name)
            (mirror / name).write_text("rebuild\n")
        done = self.run_script("sync", str(mirror), str(real))
        self.assertNotEqual(done.returncode, 0)
        self.assertIn("collide", done.stderr)
        for name in names:
            self.assertEqual((real / name).read_text(), "replacement\n")

    def test_moved_checkout_build_and_clean(self):
        repo = self.make_repo(self.tmp, "repo  moved")
        real = repo / "kernel-open"
        for path in ("Makefile", "version.mk", "utils.mk", "tools/kbuild_m.sh",
                     "tools/timer-timeout-build-product.py"):
            (repo / path).parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / path, repo / path)
        (repo / "src/nvidia/Makefile").write_text("clean:\n\t@true\n")
        kernel = self.tmp / "kernel"
        kernel.mkdir()
        (kernel / "Makefile").write_text('clean:\n\trm -f "$(M)/Module.symvers"\n')
        output = real / "Module.symvers"
        output.write_text("old\n")
        result = self.run_script("mirror", str(real), "uvm_bridge", "modeset_bridge")
        self.assertEqual(result.returncode, 0, result.stderr)
        mirror = Path(result.stdout.strip())
        link = mirror / output.name
        link.unlink()
        link.write_text("new\n")
        done = self.run_script("sync", str(mirror), str(real))
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(output.read_text(), "new\n")
        # Simulate another unrecorded output that kbuild unlinks.
        bridge = real / "uvm_bridge/Module.symvers"
        bridge.write_text("old\n")
        done = subprocess.run(
            ["make", "-f", str(repo / "Makefile"), "clean", f"KERNEL_OUTPUT={kernel}"],
            cwd=self.tmp, env=dict(os.environ, TMPDIR=str(self.tmpdir), RUSTC="true"),
            capture_output=True, text=True, timeout=60,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertFalse(output.exists())
        self.assertFalse(bridge.exists())

    def test_makefile_builds_in_place_without_the_helper(self) -> None:
        # The DKMS source packages do not install tools/kbuild_m.sh: M= must
        # then be the real kernel-open path and the sync/unsync recipe lines
        # must succeed without doing anything.
        lines = (ROOT / "Makefile").read_text().splitlines()
        definitions = [
            line for line in lines
            if line.startswith(("nv_rs_without_kbuild_m = ", "NV_RS_KBUILD_M = "))
        ]
        self.assertEqual(len(definitions), 2)
        recipes = [
            line for line in lines
            if line.startswith("\t") and 'tools/kbuild_m.sh" ' in line
        ]
        self.assertEqual(len(recipes), 4)
        repo = self.make_repo(self.tmp, "packaged")
        makefile = self.tmp / "packaged.mk"
        makefile.write_text("\n".join([
            f"ROOT := {repo}", *definitions,
            "check:", "\t@printf '%s\\n' \"$(NV_RS_KBUILD_M)\"", *recipes, "",
        ]))
        done = subprocess.run(
            ["make", "-s", "-f", str(makefile), "check"],
            capture_output=True, text=True, check=False, timeout=60,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout.strip(), str(repo / "kernel-open"))


if __name__ == "__main__":
    unittest.main()