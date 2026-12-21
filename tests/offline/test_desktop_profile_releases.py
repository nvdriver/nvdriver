"""tools/desktop_release.sh takes its supported releases from the compiled-in driver profiles, not a fixed list."""
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
DESKTOP_RELEASE = ROOT / "tools/desktop_release.sh"
PROFILE_DIR = ROOT / "src/nvidia/src/profile"
PROFILE_RS = ROOT / "src/nvidia/src/profile.rs"


def _bash(
    script: str, *, profile_dir: Path | None = None, env: dict[str, str] | None = None
) -> subprocess.CompletedProcess:
    full_env = {"PATH": "/usr/bin:/bin", "LC_ALL": "C"}
    if profile_dir is not None:
        full_env["NV_RS_PROFILE_DIR"] = str(profile_dir)
    full_env.update(env or {})
    return subprocess.run(
        ["bash", "-c", f'. "$1"\n{script}', "test", str(DESKTOP_RELEASE)],
        text=True,
        capture_output=True,
        env=full_env,
        check=False,
    )


def _fake_profiles(tmp: Path, releases: list[str], unregistered: list[str] | None = None) -> Path:
    """A profile directory and its registry (`<dir>.rs`, the default NV_RS_PROFILE_RS) declaring `releases`; the
    `unregistered` releases get a profile file the registry does not declare."""
    d = tmp / "profile"
    d.mkdir()
    # the profile directory also holds a non-release module and the per-release data directories
    (d / "gmc_keys.rs").write_text("")
    registry = ["pub mod gmc_keys;"]
    for r in releases + (unregistered or []):
        stem = "v" + r.replace(".", "_")
        (d / f"{stem}.rs").write_text("")
        (d / stem).mkdir()
        if r in releases:
            registry.append(f"pub mod {stem};")
    (tmp / "profile.rs").write_text("\n".join(registry) + "\n")
    return d


class DesktopProfileReleaseTests(unittest.TestCase):
    def test_the_tree_lists_its_own_profiles(self):
        registered = set(PROFILE_RS.read_text().splitlines())
        expected = sorted(
            (
                p.stem[1:].replace("_", ".")
                for p in PROFILE_DIR.glob("v*_*_*.rs")
                if f"pub mod {p.stem};" in registered
            ),
            key=lambda r: tuple(int(x) for x in r.split(".")),
        )
        self.assertTrue(expected, "the tree compiles in at least one driver profile")
        r = _bash("nv_rs_profile_releases")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(r.stdout.split(), expected)

    def test_every_profile_release_is_a_form_of_its_major(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = _fake_profiles(Path(tmp), ["615.71.09", "620.85.02", "621.73.03"])
            for release, form in [("615.71.09", "615"), ("620.85.02", "620"), ("621.73.03", "621"), ("580.178.04", "580")]:
                r = _bash(
                    'nv_rs_desktop_release test-kernel && printf "%s %s\\n" "$NV_RS_RELEASE" "$NV_RS_FORM"',
                    profile_dir=d,
                    env={"NV_RS_DRIVER_VERSION": release},
                )
                self.assertEqual(r.returncode, 0, r.stderr)
                self.assertEqual(r.stdout.split(), [release, form])

    def test_a_release_without_a_profile_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = _fake_profiles(Path(tmp), ["615.71.09", "620.85.02"])
            # the major alone, another patch level of a profile's major, and a release with no profile
            for release in ["620", "620.85.03", "621.73.03", "615.71.09.1"]:
                r = _bash("nv_rs_desktop_release test-kernel", profile_dir=d, env={"NV_RS_DRIVER_VERSION": release})
                self.assertEqual(r.returncode, 1, release)
                self.assertIn(f"'{release}' is not supported", r.stderr)
                self.assertIn("615.71.09 620.85.02", r.stderr)

    def test_a_profile_file_the_registry_does_not_declare_is_not_compiled_in(self):
        with tempfile.TemporaryDirectory() as tmp:
            d = _fake_profiles(Path(tmp), ["615.71.09", "620.85.02"], unregistered=["999.1.1"])
            r = _bash("nv_rs_profile_releases", profile_dir=d)
            self.assertEqual(r.stdout.split(), ["615.71.09", "620.85.02"])
            r = _bash("nv_rs_desktop_release test-kernel", profile_dir=d, env={"NV_RS_DRIVER_VERSION": "999.1.1"})
            self.assertEqual(r.returncode, 1)
            self.assertIn("'999.1.1' is not supported", r.stderr)
            # a commented-out or differently named declaration does not count either
            (Path(tmp) / "profile.rs").write_text("// pub mod v615_71_09;\npub mod v620_85_02_old;\n")
            r = _bash("nv_rs_profile_releases", profile_dir=d)
            self.assertEqual((r.returncode, r.stdout), (0, ""), r.stderr)

    def test_release_args_select_the_profile_for_every_profile_form(self):
        for form, release in [("615", "615.71.09"), ("620", "620.85.02")]:
            r = _bash(f"nv_rs_release_args {form} {release}")
            self.assertEqual(r.returncode, 0, r.stderr)
            self.assertEqual(
                r.stdout.strip(), f"gsp_abi=580 ga10x_gsp_rm={release} driver_version={release}"
            )
        r = _bash("nv_rs_release_args 580 580.178.04")
        self.assertEqual(r.stdout.strip(), "gsp_abi=580 driver_version=580.178.04")
        for form in ["", "gmc", "62x"]:
            r = _bash(f"nv_rs_release_args '{form}' 620.85.02")
            self.assertEqual(r.returncode, 1, form)
            self.assertIn("unknown desktop release form", r.stderr)

    def test_a_profile_hook_differs_by_form_and_by_release(self):
        with tempfile.TemporaryDirectory() as tmp:
            hook = Path(tmp) / "nvidia-rs-boot.sh"
            # a hook a 615 install wrote (printf %q of FORM= and DRIVER_VER=)
            hook.write_text("PCI_BDF=0000:01:00.0\nFORM=615\nINSTALL_KVER=test-kernel\nDRIVER_VER=615.71.09\n")
            cases = [
                ("615", "615.71.09", 1),
                ("620", "620.85.02", 0),
                ("615", "615.71.10", 0),
                ("580", "580.178.04", 0),
            ]
            for form, release, rc in cases:
                r = _bash(f'NV_RS_BOOT_HOOK="{hook}"\nnv_rs_hook_differs {form} {release}')
                self.assertEqual(r.returncode, rc, (form, release, r.stderr))
            r = _bash(f'NV_RS_BOOT_HOOK="{hook}"\nnv_rs_hook_release')
            self.assertEqual(r.stdout.split(), ["615", "615.71.09"])
            hook.write_text("PCI_BDF=0000:01:00.0\nFORM=620\nINSTALL_KVER=test-kernel\nDRIVER_VER=620.85.02\n")
            r = _bash(f'NV_RS_BOOT_HOOK="{hook}"\nnv_rs_hook_release')
            self.assertEqual(r.stdout.split(), ["620", "620.85.02"])
            r = _bash(f'NV_RS_BOOT_HOOK="{hook}"\nnv_rs_hook_differs 620 620.85.02')
            self.assertEqual(r.returncode, 1, r.stderr)

    def test_only_a_profile_form_needs_the_release_firmware(self):
        stub = "fw_file_exists() { return 1; }\n"
        r = _bash(stub + "nv_rs_release_fw_missing test-kernel 580 580.178.04")
        self.assertEqual((r.returncode, r.stdout), (0, ""), r.stderr)
        r = _bash(stub + "nv_rs_release_fw_missing test-kernel 620 620.85.02")
        self.assertEqual(r.returncode, 0, r.stderr)
        self.assertEqual(
            r.stdout.split(),
            ["nvidia/620.85.02/gsp_ga10x.bin", "(missing)", "nvidia/620.85.02/ucodes_ga10x.bin", "(missing)"],
        )


if __name__ == "__main__":
    unittest.main()
