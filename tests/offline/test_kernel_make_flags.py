"""Verify incremental builds and compiler failures using the production Makefile."""

import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[2]
SUBPROCESS_TIMEOUT = 60


class KernelMakeFlagsTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory(dir="/tmp")
        self.addCleanup(tmp.cleanup)
        self.root = root = Path(tmp.name)
        for name in ("utils.mk", "src/nvidia/Makefile", "tools/timer-timeout-build-product.py",
                     "src/common/abi/src/lib.rs"):
            destination = root / name
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / name, destination)
        for name in ("src/nvidia/src", "src/nvidia/kernel", "kernel-open/nvidia", "headers"):
            (root / name).mkdir(parents=True)
        self.library = root / "kernel-open/nvidia/libnv_rs_abi.rlib"
        self.compiler = root / "record arguments"
        self.log = root / "compiler.log"
        # An empty version response keeps the configuration key stable when
        # the fixture compiler disappears, so the cached case stays cached.
        self.compiler.write_text(
            '#!/bin/sh\n[ "$1" != -vV ] || exit 0\n'
            'printf "compile\\n" >> "$COMPILER_LOG"\n'
            'for output do :; done\nprintf "%s\\n" "$@" > "$output"\n'
        )
        self.compiler.chmod(0o755)
        self.env = dict(os.environ, LC_ALL="C", RUSTC=str(self.compiler),
                        COMPILER_LOG=str(self.log), NV_RS_ARCH="x86_64",
                        KERNEL_OUTPUT=str(root / "headers"))
        for name in ("GNUMAKEFLAGS", "MAKEFLAGS", "MFLAGS", "MAKEOVERRIDES", "TARGET_STOCK_ABI",
                     "NV_RS_TARGET_STOCK_ABI"):
            self.env.pop(name, None)

    def make(self, *args, check=True):
        return subprocess.run(
            ["make", "-C", str(self.root / "src/nvidia"), *map(str, args)],
            env=self.env, capture_output=True, text=True, check=check,
            timeout=SUBPROCESS_TIMEOUT,
        )

    def compile_count(self):
        return self.log.read_text().count("compile\n")

    def use_jobserver_compiler(self):
        self.compiler.write_text("""#!/usr/bin/env python3
import os
import stat
import sys
from pathlib import Path
if sys.argv[1] == "-vV":
    sys.exit(0)
flags = os.environ["MAKEFLAGS"].partition(" -- ")[0].split()
# The last setting wins. GNU Make 4.4 can explicitly disable pipe access
# for a non-recursive command by appending --jobserver-auth=-2,-2.
auth = next(f.partition("=")[2] for f in reversed(flags)
            if f.startswith(("--jobserver-auth=", "--jobserver-fds=")))
if auth.startswith("fifo:"):
    if not stat.S_ISFIFO(os.stat(auth[5:]).st_mode):
        sys.exit("jobserver path is not a FIFO")
elif auth == "-2,-2":
    sys.exit("jobserver disabled in a default parallel build")
else:
    reader, writer = (os.fstat(int(fd)) for fd in auth.split(","))
    if not stat.S_ISFIFO(reader.st_mode) or not os.path.samestat(reader, writer):
        sys.exit("jobserver descriptors do not name the same pipe")
with open(os.environ["COMPILER_LOG"], "a") as log:
    print(sys.argv[sys.argv.index("--crate-name") + 1], file=log)
Path(sys.argv[-1]).touch()
""")

    def test_parallel_compiler_inherits_the_make_jobserver(self):
        self.use_jobserver_compiler()
        for name in ("src/nvidia/src/lib.rs", "src/nvidia/kernel/lib.rs",
                     "src/nvidia/kernel/rmapi_memory.rs", "rust-toolchain.toml"):
            (self.root / name).touch()
        archive = self.library.with_name("libnv_rs_kernel.a")
        result = self.make("-j2", archive, check=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(archive.is_file())

    def test_parallel_codegen_compilers_inherit_the_make_jobserver(self):
        self.use_jobserver_compiler()
        (self.root / "src/nvidia/src/lib.rs").touch()
        # Stop after the last compiler, before any real linker or object checks.
        linker = self.root / "linker"
        linker.write_text('#!/bin/sh\n[ "$1" != -r ] || exit 42\n')
        linker.chmod(0o755)
        for path, command, extra, crate in (
            ("tests/software-manager/codegen.mk", ["make", "-f"], "", "software_manager_codegen"),
            ("tools/test_gpu_arch_codegen.sh", ["sh"], "-Cdebuginfo=0", "nv_arch_audit"),
            ("tools/test_gpu_arch_codegen.sh", ["sh"], "", "nv_arch_audit"),
        ):
            with self.subTest(path=path, extra=extra):
                script = self.root / path
                script.parent.mkdir(parents=True, exist_ok=True)
                shutil.copyfile(ROOT / path, script)
                self.log.unlink(missing_ok=True)
                result = subprocess.run(
                    [*command, str(script)], cwd=self.root,
                    env=dict(self.env, MAKEFLAGS="-j2", RUST_KERNEL_EXTRA_FLAGS=extra, LD=str(linker)),
                    capture_output=True, text=True, check=False, timeout=SUBPROCESS_TIMEOUT,
                )
                self.assertNotEqual(result.returncode, 0)
                self.assertIn("Error 42", result.stderr)
                self.assertEqual(self.log.read_text().splitlines(), ["nv_rs_abi", "nv_rs_core", crate])

    def test_parallel_non_build_modes_do_not_compile(self):
        self.make(self.library)
        before = self.compile_count()
        for option, status in (("-n", 0), ("-q", 1), ("-t", 0)):
            with self.subTest(option=option):
                result = self.make("-j2", "-B", option, self.library, check=False)
                self.assertEqual(result.returncode, status, result.stderr)
                self.assertEqual(self.compile_count(), before)

    def test_changing_ibt_rebuilds_an_existing_rust_library_once(self):
        self.make(self.library, "NV_RS_KERNEL_IBT=0")
        self.assertNotIn("cf-protection=branch", self.library.read_text().splitlines())
        self.make(self.library, "NV_RS_KERNEL_IBT=1")
        self.assertIn("cf-protection=branch", self.library.read_text().splitlines())
        before = self.compile_count()
        self.make(self.library, "NV_RS_KERNEL_IBT=1")
        self.assertEqual(self.compile_count(), before)

    def test_target_stock_abi_selects_the_uvm_layouts(self):
        shutil.copyfile(ROOT / "tools/stock_abi.py", self.root / "tools/stock_abi.py")
        shutil.copytree(ROOT / "src/nvidia/src/profile", self.root / "src/nvidia/src/profile")
        probe = self.root / "probe.mk"
        probe.write_text(f"ROOT := {self.root}\ninclude $(ROOT)/utils.mk\n"
                         "word:;@echo $(NV_RS_UVM_ABI_620)\n")

        def word(target, name="TARGET_STOCK_ABI"):
            return subprocess.run(
                ["make", "-s", "-f", str(probe), "word"], cwd=self.root,
                env=dict(self.env, **{name: target}), capture_output=True, text=True,
                check=False, timeout=SUBPROCESS_TIMEOUT,
            )

        # 615 and 621 are driver profiles only the modeset bridge serves: no UVM layouts, no parse error.
        for target, expected in (("", "0"), ("580", "0"), ("620", "1"), ("620.73.04", "1"),
                                 ("615", "none"), ("615.71.09", "none"), ("621.73.03", "none")):
            for name in ("TARGET_STOCK_ABI", "NV_RS_TARGET_STOCK_ABI"):
                with self.subTest(target=target, name=name):
                    proc = word(target, name)
                    self.assertEqual((proc.returncode, proc.stdout.strip()), (0, expected), proc.stderr)
        for target in ("570", "620.x", "6200"):
            with self.subTest(target=target):
                proc = word(target)
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("unsupported target stock ABI", proc.stderr)

    def test_executable_path_with_spaces(self):
        self.make(self.library, f"RUSTC={self.compiler}")
        before = self.compile_count()
        self.make(self.library, f"RUSTC={self.compiler}")
        self.assertEqual(self.compile_count(), before)
        self.make("-B", self.library, f"RUSTC={self.compiler}")
        self.assertGreater(self.compile_count(), before)

    def test_command_line_path_matches_recipe_lookup(self):
        bindir = self.root / "compiler bin"
        bindir.mkdir()
        compiler = "nvdriver-test-rustc"
        (bindir / compiler).symlink_to(self.compiler)
        inherited = self.env["PATH"]
        override = f"{bindir}:{inherited}"
        args = (f"RUSTC={compiler}", "NV_RS_KERNEL_IBT=0")
        self.make(self.library, *args, f"PATH={override}")
        before = self.compile_count()
        self.make(self.library, *args, f"PATH={override}")
        self.assertEqual(self.compile_count(), before)
        self.make("-B", self.library, *args, f"PATH={override}")
        self.assertGreater(self.compile_count(), before)
        before = self.compile_count()
        original = self.library.read_bytes()
        self.env["PATH"] = override
        for force in ([], ["-B"]):
            with self.subTest(force=force):
                proc = self.make(*force, self.library, *args,
                                 f"PATH={inherited}", check=False)
                self.assertNotEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                self.assertIn("rustc not found", proc.stderr)
                self.assertEqual(self.library.read_bytes(), original)
                self.assertEqual(self.compile_count(), before)

    def test_missing_compiler_fails_even_with_cached_library(self):
        self.make(self.library, "NV_RS_KERNEL_IBT=0")
        before = self.compile_count()
        original = self.library.read_bytes()
        self.compiler.unlink()
        for compiler in ("", str(self.compiler)):
            for force in ([], ["-B"]):
                with self.subTest(compiler=compiler, force=force):
                    proc = self.make(*force, self.library, f"RUSTC={compiler}",
                                     "NV_RS_KERNEL_IBT=0", check=False)
                    self.assertNotEqual(proc.returncode, 0, proc.stdout + proc.stderr)
                    self.assertIn("rustc not found", proc.stderr)
                    self.assertNotIn("(ignored)", proc.stderr)
                    self.assertEqual(self.library.read_bytes(), original)
                    self.assertEqual(self.compile_count(), before)

    def test_non_executable_compiler_is_rejected(self):
        self.compiler.chmod(0o644)
        proc = self.make(self.library, check=False)
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("rustc not found", proc.stderr)

    def test_clean_does_not_require_compiler(self):
        self.make(self.library)
        self.make("clean", "RUSTC=")
        self.assertFalse(self.library.exists())

    def test_nonzero_compiler_exit_is_fatal(self):
        self.make(self.library)
        original = self.library.read_bytes()
        self.compiler.write_text("#!/bin/sh\n[ \"$1\" != -vV ] || exit 0\nexit 23\n")
        proc = self.make("-B", self.library, check=False)
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("Error 23", proc.stderr)
        self.assertNotIn("(ignored)", proc.stderr)
        self.assertEqual(self.library.read_bytes(), original)

    def configure_arm64_scs(self):
        self.env["NV_RS_ARCH"] = "arm64"
        for name in ("NV_RS_KERNEL_SCS", "NV_RS_KERNEL_ARM64_PAC", "NV_RS_KERNEL_ARM64_BTI"):
            self.env.pop(name, None)
        for name in ("rust-toolchain.toml", "Cargo.lock"):
            shutil.copyfile(ROOT / name, self.root / name)
        cargo = self.root / "record-cargo"
        cargo.write_text(
            '#!/bin/sh\nset -eu\nfor out do :; done\nmkdir -p "$out"\n'
            'printf "%s\\n" "$RUSTFLAGS" > "$out/libcore-test.rlib"\n'
            'touch "$out/libcompiler_builtins-test.rlib"\n'
        )
        cargo.chmod(0o755)
        self.env["CARGO"] = str(cargo)
        (self.root / "headers/.config").write_text(
            "CONFIG_ARM64_PTR_AUTH_KERNEL=y\nCONFIG_SHADOW_CALL_STACK=y\n"
        )

    def test_direct_codegen_prepares_arm64_sysroot_before_first_compile(self):
        self.configure_arm64_scs()
        # Stop at the first rustc invocation, before any host linker is needed.
        self.compiler.write_text(
            '#!/bin/sh\nset -eu\n[ "$1" != -vV ] || exit 0\n'
            'for arg do case "$arg" in --sysroot=*) root=${arg#*=};; esac; done\n'
            'lib="$root/lib/rustlib/aarch64-unknown-none/lib"\n'
            'test -f "$lib/libcompiler_builtins.rlib"\n'
            'grep -q -- "-Z fixed-x18" "$lib/libcore.rlib"\n'
            'echo "sysroot ready" >&2\nexit 42\n'
        )
        for base in (self.root, None):
            if base is None:
                # The same two entry points from a checkout whose path
                # contains spaces: their own include line and the
                # sysroot-ready target/prerequisite must survive make's
                # whitespace splitting, not only utils.mk's.
                base = self.root / "space repo"
                shutil.copytree(
                    self.root, base,
                    ignore=shutil.ignore_patterns("space repo"),
                )
            for path, command, extra in (
                ("tests/software-manager/codegen.mk", ["make", "-f"], ""),
                ("tools/test_gpu_arch_codegen.sh", ["sh"], "-Cdebuginfo=0"),
            ):
                with self.subTest(path=str(base.relative_to(self.root)) + "/" + path):
                    script = base / path
                    script.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copyfile(ROOT / path, script)
                    # An exported MAKEFILES must not leak its entries into
                    # codegen.mk's ROOT derivation, nor may a missing entry,
                    # which make leaves out of MAKEFILE_LIST, defeat it.
                    shared = self.root / "shared.mk"
                    shared.write_text("")
                    preloads = f"{self.root / 'missing.mk'} {shared}"
                    result = subprocess.run(
                        [*command, str(script)], cwd=self.root,
                        env=dict(self.env, RUST_KERNEL_EXTRA_FLAGS=extra,
                                 MAKEFILES=preloads),
                        capture_output=True, text=True,
                        check=False, timeout=SUBPROCESS_TIMEOUT,
                    )
                    self.assertNotEqual(result.returncode, 0)
                    self.assertIn("sysroot ready", result.stderr)
                    if path == "tests/software-manager/codegen.mk":
                        # The documented invocation form: a bare relative
                        # -f from the repository root -- a filename with no
                        # preceding separator, which the %/ pattern of the
                        # ROOT derivation cannot match.
                        result = subprocess.run(
                            ["make", "-f", path], cwd=base,
                            env=dict(self.env, RUST_KERNEL_EXTRA_FLAGS=extra,
                                     MAKEFILES=preloads),
                            capture_output=True, text=True,
                            check=False, timeout=SUBPROCESS_TIMEOUT,
                        )
                        self.assertNotEqual(result.returncode, 0)
                        self.assertIn("sysroot ready", result.stderr)
                        if base != self.root:
                            # A relative -f whose path contains spaces:
                            # ROOT derives to "space repo" and must resolve
                            # through ONE quoted shell cd -- abspath would
                            # resolve the fragments as separate words and
                            # splice them with a plain space.
                            result = subprocess.run(
                                ["make", "-f",
                                 "space repo/tests/software-manager/codegen.mk"],
                                cwd=self.root,
                                env=dict(self.env, RUST_KERNEL_EXTRA_FLAGS=extra,
                                         MAKEFILES=preloads),
                                capture_output=True, text=True,
                                check=False, timeout=SUBPROCESS_TIMEOUT,
                            )
                            self.assertNotEqual(result.returncode, 0)
                            self.assertIn("sysroot ready", result.stderr)
                            # An absolute -f whose path contains CONSECUTIVE
                            # spaces: make's list functions collapse them
                            # inside the ROOT derivation, and the include of
                            # utils.mk would point at a directory that does
                            # not exist.
                            dbl = self.root / "repo  spaced"
                            shutil.copytree(
                                self.root, dbl,
                                ignore=shutil.ignore_patterns(
                                    "repo  spaced", "space repo"),
                            )
                            (dbl / "tests/software-manager").mkdir(
                                parents=True, exist_ok=True)
                            shutil.copyfile(ROOT / path, dbl / path)
                            result = subprocess.run(
                                ["make", "-f", str(dbl / path)],
                                cwd=self.root,
                                env=dict(self.env, RUST_KERNEL_EXTRA_FLAGS=extra,
                                         MAKEFILES=preloads),
                                capture_output=True, text=True,
                                check=False, timeout=SUBPROCESS_TIMEOUT,
                            )
                            self.assertNotEqual(result.returncode, 0)
                            self.assertIn("sysroot ready", result.stderr)

    def test_arm64_scs_uses_fixed_x18_without_unsupported_sanitizer(self):
        self.configure_arm64_scs()
        self.make(self.library)
        flags = self.library.read_text().splitlines()
        self.assertIn("branch-protection=pac-ret", flags)
        self.assertIn("fixed-x18", flags)
        root = Path(next(f.split("=", 1)[1] for f in flags if f.startswith("--sysroot=")))
        core = root / "lib/rustlib/aarch64-unknown-none/lib/libcore.rlib"
        self.assertIn("-Z fixed-x18", core.read_text())
        self.assertIn("-Cllvm-args=--max-store-memcpy=4096", flags)
        self.assertIn("-Cllvm-args=--max-store-memset=4096", flags)
        self.assertIn("-Cllvm-args=--max-store-memmove=32", flags)
        self.assertIn("unsafe-allow-abi-mismatch=branch-protection,fixed-x18", flags)
        self.assertNotIn("sanitizer=shadow-call-stack", flags)
        self.assertNotIn("target-feature=+reserve-x18", flags)

    def test_arm64_sysroot_flag_survives_consecutive_spaces(self):
        # A repository path with consecutive spaces: the sysroot flag must
        # not pass through make's list functions. filter-out splits on
        # every whitespace run, so the double space inside the quoted flag
        # would collapse and rustc would look in a different directory.
        self.configure_arm64_scs()
        spaced = self.root / "repo  spaced"
        shutil.copytree(self.root, spaced,
                        ignore=shutil.ignore_patterns("repo  spaced"))
        library = spaced / "kernel-open/nvidia/libnv_rs_abi.rlib"
        done = subprocess.run(
            ["make", "-C", str(spaced / "src/nvidia"), str(library)],
            env=self.env, capture_output=True, text=True, check=False,
            timeout=SUBPROCESS_TIMEOUT,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        flags = library.read_text().splitlines()
        sysroots = [f for f in flags if f.startswith("--sysroot=")]
        self.assertEqual(len(sysroots), 1, flags)
        root = Path(sysroots[0].split("=", 1)[1].strip("'"))
        self.assertIn("repo  spaced", str(root),
                      "the consecutive spaces collapsed in the sysroot flag")
        core = root / "lib/rustlib/aarch64-unknown-none/lib/libcore.rlib"
        self.assertTrue(core.is_file(), f"the sysroot resolved to {root}")

    def pci_fixtures_recipe(self):
        """The host-adapter CC recipe line, extracted from the production
        Makefile so the test drives the real text, not a copy of it."""
        lines = [
            line
            for line in (ROOT / "Makefile").read_text().splitlines()
            if line.startswith("\t") and "pci-fixtures.c -o target/pci-fixtures" in line
        ]
        self.assertEqual(len(lines), 1, "expected exactly one pci-fixtures recipe line")
        return lines[0]

    def shell_quote_definition(self):
        """The production nv_rs_shell_quote line from utils.mk: a recipe
        extracted into a fixture makefile that does not include utils.mk
        needs the definition its $(call) resolves through."""
        return next(
            line
            for line in (ROOT / "utils.mk").read_text().splitlines()
            if line.startswith("nv_rs_shell_quote")
        )

    def tool_dispatch_definition(self):
        """The production nv_rs_tool_dispatch line from utils.mk: the
        recipe lines the fixtures extract $(call) it, and the fixture
        makefiles include neither the production Makefile nor utils.mk.
        src/nvidia/Makefile dispatches its LD/OBJCOPY overrides through
        the same definition."""
        return next(
            line
            for line in (ROOT / "utils.mk").read_text().splitlines()
            if line.startswith("nv_rs_tool_dispatch = ")
        )

    def test_host_adapter_cc_takes_a_command_or_a_spaced_executable(self):
        # A CC override is either one executable path -- which may itself
        # contain spaces -- or a command with arguments (ccache gcc -m64).
        # The recipe must run both forms: the whole value quoted only when
        # it names an executable, split into command and arguments otherwise.
        recipe = self.pci_fixtures_recipe()
        makefile = self.root / "cc.mk"
        makefile.write_text(
            f"{self.shell_quote_definition()}\n"
            f"{self.tool_dispatch_definition()}\n"
            f"ROOT := {self.root}\ncc-test:\n{recipe}\n"
        )
        (self.root / "target").mkdir(exist_ok=True)

        def run(cc):
            return subprocess.run(
                ["make", "-s", "-f", str(makefile), "cc-test", f"CC={cc}"],
                env=self.env, capture_output=True, text=True, check=False,
                timeout=SUBPROCESS_TIMEOUT,
            )

        # One executable path with a space in it: quoted as a whole, so the
        # spaced path reaches the shell as one command.
        done = run(str(self.compiler))
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn(
            "-std=c11", (self.root / "target" / "pci-fixtures").read_text()
        )

        # An executable path with an apostrophe in it: the quoting must
        # survive the shell's own quote character, not just spaces.
        quoted = self.root / "co'mpiler"
        shutil.copyfile(self.compiler, quoted)
        quoted.chmod(0o755)
        done = run(str(quoted))
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn(
            "-std=c11", (self.root / "target" / "pci-fixtures").read_text()
        )

        # A command with arguments: the command word carries no space of
        # its own (an executable path with spaces PLUS arguments is the
        # ambiguous form no shell can split), so the split branch runs it
        # with the override's arguments ahead of the recipe's own flags.
        # The word is relative: the recipe cd's to ROOT first, and an
        # absolute word would inherit any space in the temporary directory
        # the fixture runs under -- the ambiguous form this case excludes.
        recorder = self.root / "recorder"
        shutil.copyfile(self.compiler, recorder)
        recorder.chmod(0o755)
        done = run("./recorder -m64")
        self.assertEqual(done.returncode, 0, done.stderr)
        args = (self.root / "target" / "pci-fixtures").read_text().splitlines()
        self.assertEqual(args[0], "-m64")
        self.assertIn("-std=c11", args)

    def audit_recipe(self):
        """The modules recipe's audit invocation, extracted from the
        production Makefile so the tests drive the real text: the path is
        resolved in the shell -- make's $(realpath) word-splits a spaced
        path -- and exported before the cd to ROOT."""
        lines = (ROOT / "Makefile").read_text().splitlines()
        hits = [i for i, line in enumerate(lines) if "tools/check_kernel_module.py" in line]
        self.assertEqual(len(hits), 1, "expected exactly one checker invocation")
        block = lines[hits[0] - 3 : hits[0] + 1]
        self.assertTrue(block[0].startswith("\tKERNEL_OUTPUT=$$(CDPATH= cd --"), block[0])
        return "\n".join(block)

    def write_audit_checker(self, directory):
        """A stand-in checker that prints the KERNEL_OUTPUT it received
        from its environment and fails when it received nothing -- the
        silent fallback shape of the real one."""
        checker = directory / "tools" / "check_kernel_module.py"
        checker.write_text(
            "import os, sys\n"
            "received = os.environ.get('KERNEL_OUTPUT', '')\n"
            "print(received)\n"
            "sys.exit(0 if received else 1)\n"
        )

    def test_audit_receives_a_spaced_kernel_output_path(self):
        # The recipe must resolve the path in the shell, quoted as one
        # word, so a spaced KERNEL_OUTPUT reaches the checker as one
        # directory instead of being word-split into a missing config.
        recipe = self.audit_recipe()
        self.write_audit_checker(self.root)
        kernel_out = self.root / "kernel output"
        kernel_out.mkdir()
        makefile = self.root / "audit.mk"
        makefile.write_text(
            f"{self.shell_quote_definition()}\n"
            f"ROOT := {self.root}\naudit:\n{recipe}\n"
        )

        done = subprocess.run(
            ["make", "-s", "-f", str(makefile), "audit", f"KERNEL_OUTPUT={kernel_out}"],
            env=self.env, capture_output=True, text=True, check=False,
            timeout=SUBPROCESS_TIMEOUT,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout.strip(), str(kernel_out.resolve()))

    def test_audit_exports_a_derived_kernel_output(self):
        # KERNEL_OUTPUT derived from KDIR is a make variable, not an
        # environment one: without the export the checker never receives
        # it and silently falls back to the running kernel's config. The
        # fixture derives the path inside the makefile and drops it from
        # the environment -- a command-line override is exported by make
        # itself and would mask the gap.
        recipe = self.audit_recipe()
        self.write_audit_checker(self.root)
        kernel_out = self.root / "kernel output"
        kernel_out.mkdir()
        makefile = self.root / "audit-derived.mk"
        makefile.write_text(
            f"{self.shell_quote_definition()}\n"
            f"ROOT := {self.root}\n"
            f"KERNEL_OUTPUT := {kernel_out}\n"
            f"audit:\n{recipe}\n"
        )
        env = dict(self.env)
        env.pop("KERNEL_OUTPUT", None)

        done = subprocess.run(
            ["make", "-s", "-f", str(makefile), "audit"],
            env=env, capture_output=True, text=True, check=False,
            timeout=SUBPROCESS_TIMEOUT,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout.strip(), str(kernel_out.resolve()))

    def test_audit_resolves_a_relative_kernel_output_from_make_cwd(self):
        # A relative KERNEL_OUTPUT names a directory under the directory
        # make runs in -- the same basis the kernel build's -C flag
        # resolves it from -- not under ROOT. The recipe must resolve the
        # path before cd-ing to ROOT.
        recipe = self.audit_recipe()
        work = self.root / "work"
        repo = work / "repo"
        (repo / "tools").mkdir(parents=True)
        self.write_audit_checker(repo)
        kernel_out = work / "kernel output"
        kernel_out.mkdir()
        makefile = work / "audit.mk"
        makefile.write_text(
            f"{self.shell_quote_definition()}\n"
            f"ROOT := {repo}\naudit:\n{recipe}\n"
        )

        done = subprocess.run(
            ["make", "-s", "-f", str(makefile), "audit", "KERNEL_OUTPUT=kernel output"],
            env=self.env, capture_output=True, text=True, check=False,
            cwd=str(work), timeout=SUBPROCESS_TIMEOUT,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout.strip(), str(kernel_out.resolve()))

    def test_audit_clears_cdpath_for_its_resolution_cd(self):
        # An exported CDPATH entry can resolve a relative KERNEL_OUTPUT
        # somewhere other than make's cwd, and a directory found through a
        # CDPATH search is printed by cd to stdout -- ahead of the pwd -P
        # the recipe captures. The command substitution would then hold two
        # lines and the checker would receive garbage instead of one path.
        # Clearing CDPATH for the resolution cd keeps it cwd-relative and
        # silent, the same clearing tools/kbuild_m.sh abs_path applies.
        recipe = self.audit_recipe()
        work = self.root / "work"
        repo = work / "repo"
        (repo / "tools").mkdir(parents=True)
        self.write_audit_checker(repo)
        kernel_out = work / "kernel output"
        kernel_out.mkdir()
        makefile = work / "audit-cdpath.mk"
        makefile.write_text(
            f"{self.shell_quote_definition()}\n"
            f"ROOT := {repo}\naudit:\n{recipe}\n"
        )

        done = subprocess.run(
            ["make", "-s", "-f", str(makefile), "audit", "KERNEL_OUTPUT=kernel output"],
            env=dict(self.env, CDPATH="."), capture_output=True, text=True,
            check=False, cwd=str(work), timeout=SUBPROCESS_TIMEOUT,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(done.stdout.strip(), str(kernel_out.resolve()))

    def write_cargo_recorder(self, path):
        """A cargo stand-in that records its arguments and the environment
        assignments the recipe placed on it, one line each."""
        path.write_text(
            '#!/bin/sh\nprintf "%s\\n" "$@" > "$RECORDED_ARGS"\n'
            'printf "offline=%s\\n" "$CARGO_NET_OFFLINE" >> "$RECORDED_ARGS"\n'
            'printf "oracle=%s\\n" "$NV_RS_PMU_SERVICE_ORACLE" >> "$RECORDED_ARGS"\n'
        )
        path.chmod(0o755)

    def test_cargo_dispatch_takes_a_command_or_a_spaced_executable(self):
        # The test target's recipe dispatches the CARGO override through
        # nv_rs_tool_dispatch, the same two forms the CC override takes:
        # one executable path -- which may contain spaces -- quoted as a
        # whole, or a command with arguments (env CARGO_NET_OFFLINE=true
        # cargo) split by the shell. Quoting the override as one word
        # ("$(CARGO)") runs the command form only if the whole value
        # names a program, and dies with status 127 otherwise.
        recipe = next(
            line
            for line in (ROOT / "Makefile").read_text().splitlines()
            if line == '\tcd "$(ROOT)" && $(call nv_rs_tool_dispatch,CARGO)'
                       ' && "$$@" test --workspace'
        )
        recorded = self.root / "recorded.txt"
        self.env["RECORDED_ARGS"] = str(recorded)
        spaced = self.root / "record cargo"
        self.write_cargo_recorder(spaced)
        recorder = self.root / "recorder"
        self.write_cargo_recorder(recorder)
        makefile = self.root / "cargo.mk"
        makefile.write_text(
            f"{self.shell_quote_definition()}\n"
            f"{self.tool_dispatch_definition()}\n"
            f"ROOT := {self.root}\ncargo-test:\n{recipe}\n"
        )

        def run(cargo):
            recorded.unlink(missing_ok=True)
            return subprocess.run(
                ["make", "-s", "-f", str(makefile), "cargo-test", f"CARGO={cargo}"],
                env=self.env, capture_output=True, text=True, check=False,
                timeout=SUBPROCESS_TIMEOUT,
            )

        # One executable path with a space in it: the dispatch quotes the
        # whole value, so it reaches the shell as one command.
        done = run(str(spaced))
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(recorded.read_text().splitlines()[:2], ["test", "--workspace"])

        # A command with arguments: the word is relative (the recipe cd's
        # to ROOT first) so an absolute word would carry any space in the
        # fixture's temporary directory into the ambiguous form. The
        # override's arguments run ahead of the recipe's own.
        done = run("CARGO_NET_OFFLINE=true ./recorder -m64")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("offline=true", recorded.read_text().splitlines())
        self.assertEqual(
            recorded.read_text().splitlines()[:3],
            ["-m64", "test", "--workspace"],
        )

        # A quoted argument stays one word: the command form evals the
        # quoted value, the shell's own parse a direct $(CARGO) expansion
        # used -- a bare unquoted split would hand the tool '"quoted' and
        # 'dir"' as two arguments (the REA_PYTHON warning-filter case).
        done = run('./recorder -C "quoted dir"')
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(
            recorded.read_text().splitlines()[:3],
            ["-C", "quoted dir", "test"],
        )

    def test_cargo_recipe_env_assignments_land_on_the_dispatched_tool(self):
        # The pmu recipe places an environment assignment between the
        # dispatch and "$@": make's variable must reach the tool's
        # environment on the command the dispatch loaded into "$@".
        recipe = next(
            line
            for line in (ROOT / "Makefile").read_text().splitlines()
            if "gpu::pmu_events::" in line and line.startswith("\tcd ")
        )
        recorded = self.root / "recorded.txt"
        self.env["RECORDED_ARGS"] = str(recorded)
        recorder = self.root / "recorder"
        self.write_cargo_recorder(recorder)
        makefile = self.root / "cargo-env.mk"
        makefile.write_text(
            f"{self.shell_quote_definition()}\n"
            f"{self.tool_dispatch_definition()}\n"
            f"ROOT := {self.root}\ncargo-env:\n{recipe}\n"
        )

        done = subprocess.run(
            ["make", "-s", "-f", str(makefile), "cargo-env", "CARGO=./recorder -m64"],
            env=self.env, capture_output=True, text=True, check=False,
            timeout=SUBPROCESS_TIMEOUT,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        lines = recorded.read_text().splitlines()
        self.assertEqual(lines[0], "-m64")
        self.assertEqual(
            lines[-1],
            f"oracle={self.root}/target/gpu-stage/original-pmu-service.txt",
        )

    def write_tool_recorder(self, path):
        """A link-tool stand-in that records its arguments, one per line."""
        path.write_text('#!/bin/sh\nprintf "%s\\n" "$@" > "$RECORDED_ARGS"\n')
        path.chmod(0o755)

    def test_kernel_link_tools_dispatch_takes_a_command_or_a_spaced_executable(self):
        # The nv-rust.o_binary and os-event audit recipes in
        # src/nvidia/Makefile dispatch the LD and OBJCOPY overrides through
        # nv_rs_tool_dispatch (utils.mk), the same two forms CARGO/CC take:
        # one executable path -- which may contain spaces -- quoted as a
        # whole, or a command with arguments split by the shell. Quoting the
        # override as one word ("$(LD)") ran the command form only when the
        # whole value named a program, and died with status 127 otherwise.
        production = (ROOT / "src/nvidia/Makefile").read_text().splitlines()
        ld_recipe = next(
            line
            for line in production
            if line.startswith(
                '\t$(call nv_rs_tool_dispatch,LD) && "$$@" -r --gc-sections'
                ' --whole-archive "$<"'
            )
        )
        objcopy_recipe = next(
            line
            for line in production
            if line.startswith(
                '\t$(call nv_rs_tool_dispatch,OBJCOPY) && "$$@" --remove-section'
            )
            and "os-event-production.o" in line
        )
        recorded = self.root / "recorded.txt"
        self.env["RECORDED_ARGS"] = str(recorded)
        spaced = self.root / "record tool"
        self.write_tool_recorder(spaced)
        plain = self.root / "record-tool"
        self.write_tool_recorder(plain)
        (self.root / "prereq.o").write_text("")
        makefile = self.root / "link-tools.mk"
        makefile.write_text(
            f"{self.shell_quote_definition()}\n"
            f"{self.tool_dispatch_definition()}\n"
            f"ROOT := {self.root}\n"
            f"link-test: prereq.o\n{ld_recipe}\n"
            f"objcopy-test:\n{objcopy_recipe}\n"
        )

        def run(target, tool, value):
            recorded.unlink(missing_ok=True)
            return subprocess.run(
                ["make", "-s", "-f", str(makefile), target, f"{tool}={value}"],
                env=self.env, capture_output=True, text=True, check=False,
                cwd=self.root, timeout=SUBPROCESS_TIMEOUT,
            )

        # A command with arguments: the override's words run ahead of the
        # recipe's own.
        done = run("link-test", "LD", "./record-tool -m elf_x86_64")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(
            recorded.read_text().splitlines()[:3],
            ["-m", "elf_x86_64", "-r"],
        )
        # An executable path with a space, quoted as one word.
        done = run("link-test", "LD", str(spaced))
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(recorded.read_text().splitlines()[0], "-r")
        # The same two forms for the audit recipe's OBJCOPY.
        done = run("objcopy-test", "OBJCOPY", "./record-tool --preserve-dates")
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(recorded.read_text().splitlines()[0], "--preserve-dates")
        done = run("objcopy-test", "OBJCOPY", str(spaced))
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(recorded.read_text().splitlines()[0], "--remove-section=.llvmbc")


if __name__ == "__main__":
    unittest.main()
