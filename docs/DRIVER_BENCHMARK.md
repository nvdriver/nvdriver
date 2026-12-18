# Driver benchmark

Run from the repository root on Linux with Python 3.10 or newer, an NVIDIA GPU,
and a working driver with its userspace CUDA library (`libcuda.so.1`). The
regular tests use Python’s standard library and the CUDA driver API. The
command-timing tests use `nvidia-smi` and `vulkaninfo` if they are installed.
Use `--libcuda /absolute/path/to/libcuda.so.1` to select a specific library.

## Capture and compare

1. With the stock driver active, run:

   ```sh
   python3 tools/driver_bench.py run --out stock.json
   ```

2. Boot or start the same machine or GPU guest with nvdriver active. Follow the
   installation and rollback instructions for your distribution and the GPU
   bring-up guide. Use the same physical GPU, kernel, CUDA userspace, benchmark
   checkout, and run options on both drivers. Keep the GPU idle before both runs.
   On a multi-GPU machine, `--pci-bdf 0000:01:00.0` selects a physical PCI address.
   [Install and rollback](INSTALL.md) · [GPU bring-up](GPU_BRINGUP_GUIDE.md)

   ```sh
   python3 tools/driver_bench.py run --out nvdriver.json
   python3 tools/driver_bench.py compare stock.json nvdriver.json
   ```

Use `run --quick` for three repetitions and a shorter per-test deadline.
The full run uses ten repetitions by default. `run --list` lists the tests and
`run --help` describes each option. Repeat `--only NAME` or `--skip NAME` to
select or omit several tests. `--reps N` changes the sample count and
`--timeout S` limits each test, including all its repetitions. Ctrl-C saves an
incomplete capture. A timed-out worker stops the run and retains completed
samples.

### Match the GPU startup state

On stock Linux drivers, the first open of an idle GPU can initialize it and
closing the last client can release that state. An already-initialized
nvdriver GPU can therefore look much faster in `init_us`,
`init_first_context_us`, `smi_wall_us` and `vulkan_wall_us`. For a like-for-like
warm comparison, enable stock persistence with `sudo nvidia-smi -pm 1`
(add `-i <GPU>` on a multi-GPU host), or configure `nvidia-persistenced`
to keep the selected GPU initialized. Run both captures with
`--gpu-state initialized` if you know both GPUs start initialized.
[NVIDIA driver persistence guide](https://docs.nvidia.com/deploy/driver-persistence/latest/overview.html)

To measure cold starts deliberately, start each capture from the same known
idle, uninitialized state and use `--gpu-state cold`. Use separate `--only cold`,
`--only smi` or `--only vulkan` captures with `--reps 1` if every sample must
be the first open. Earlier tests and repetitions can warm the GPU. Record the
procedure in the field report. Cold tool captures defer CUDA identification
until after timing. For cold `smi` on a multi-GPU host or with
`CUDA_VISIBLE_DEVICES` set, specify `--pci-bdf`. `vulkaninfo --summary`
enumerates devices system-wide.

The run records whether `nvidia-persistenced` was running at the start and
queries persistence mode after timing. If `nvidia-smi` cannot report it, the
tool reads the per-GPU procfs information or records `unknown`. A running
daemon alone does not establish persistence for the selected GPU. Compare
marks startup-sensitive rows when the recorded setup differs, or when
comparing stock with nvdriver with persistence disabled and both startup
states unknown.

Regular runs need no root and leave module management to you. The separate
`module` test times one unload and one reload of the active module. It requires
root and both `--module-cycle` and `--yes`. Use it only in an idle, disposable
GPU guest. Switch between drivers using the installation workflow above.

With `--module-cycle` the run contains only the module test, and you unbind
the GPU from the driver before starting it. The tool never unbinds, rebinds or
resets a GPU itself. Run the same command once before unbinding. The use count
(below) is the last check before the unload, and on nvidia_rs a bound GPU holds
it once it has been opened (run `nvidia-smi` first; right after a bind the count
can still be 0, and the run then performs the cycle). With the GPU still bound
the test is refused as `module_in_use` only when every other check passed, and
otherwise names the check that failed. For example, as root, first with the GPU
still bound:

```sh
python3 tools/driver_bench.py run --module-cycle --yes --pci-bdf 0000:01:00.0 --out module.json
```

Continue only if that run was refused as `module_in_use`. Otherwise fix what it
names, or leave the GPU bound and skip the module test. The count also covers
other GPUs bound to the driver (listed as PCI addresses under
`/sys/bus/pci/drivers/nvidia_rs/`, or `nvidia/` for a stock run) and open device files (`fuser -v
/dev/nvidia*`; a `kernel mount` entry there is a bind-mounted node, not a user).
Stop those processes, write down the PCI address of every GPU the driver holds,
unbind each of them, then run again:

```sh
DRV=nvidia_rs   # the driver under test: nvidia_rs, or nvidia for a stock run
ls /sys/bus/pci/drivers/$DRV/ | grep -E '^[0-9a-f]{4}:' | tee unbound-gpus.txt
while read -r bdf; do echo "$bdf" > /sys/bus/pci/drivers/$DRV/unbind; done < unbound-gpus.txt
python3 tools/driver_bench.py run --module-cycle --yes --pci-bdf 0000:01:00.0 --out module.json
```

If this second run is refused, nothing was unloaded and every GPU you unbound
stays unbound. Bind each recorded address back to the same driver (`$DRV` from
above), then let the device nodes
follow (`nvdriver-devnodes.service` if you installed it, otherwise
`tools/bind_dev_nodes.sh --bind`) and check them:

```sh
while read -r bdf; do echo "$bdf" > /sys/bus/pci/drivers/$DRV/bind; done < unbound-gpus.txt
systemctl restart nvdriver-devnodes.service
nvidia-smi
```

The reload probes the GPU again, so the driver normally binds it back; check
with `nvidia-smi` or `/sys/bus/pci/devices/ADDRESS/driver` afterwards. Because
the reload binds the GPU again, a second unload in the same run would be
refused, so the test records one cycle whatever `--reps` says. For more
samples, unbind and run again. The CUDA tests need the bound GPU and run in a
separate invocation. The module test is admitted on module-level checks only
(the expected module is loaded and healthy, plus the checks below), not on CUDA
device identification. Pass `--pci-bdf` to record which GPU the capture
belongs to.

Before unloading, the test requires that `modinfo` reports the same
`srcversion` as the running module, that the running module exposes a GNU
build-id note (`/sys/module/MODULE/notes/.note.gnu.build-id`), and that its
current parameters under `/sys/module/MODULE/parameters` can be read and passed
back to `modprobe` (a module with an unreadable or unquotable value is refused,
unset values are omitted, and an empty `pci_target`, which acquires no GPU, is
passed back as `pci_target=`). Status-only parameters such as
`sriov_reveal_armed` are not passed back.

The test also asks `modprobe --show-depends MODULE`, a dry run that loads
nothing, what the reload would do, so install patterns, soft dependencies and
aliases resolve the way they will for the reload. It must list an `insmod` of
the module. If it shows an install command that loads nothing instead, such as
a bring-up block `install nvidia_rs /bin/false` or `install nvidia* /bin/false`
(which still lets `insmod` load the module by hand), neither the reload nor the
printed recovery command could bring the driver back, and the test is refused
as `module_load_blocked`. Any other install command in the plan, also one for a
soft dependency, or a dry run that fails, is refused as
`module_loader_unverified`: the tool does not time a custom install command. In both cases unload and load the module by hand to measure it. A
`blacklist` entry only affects loads by alias and does not change the result.

Last, the test requires a use count of 0 (`/sys/module/MODULE/refcnt`): a GPU
still bound to the driver or an open device file keeps the count above 0,
`rmmod` would refuse with "in use", and the test is refused as `module_in_use`
instead. On nvidia_rs a bound GPU holds the count, which is why the GPU must be
unbound first. A failed reload is not
retried: a plain `modprobe` would apply only the modprobe.d configuration and
could bind GPUs outside the recorded `pci_target`, so the module is left as the
failed reload left it and the recovery advice below names the parameters. This narrows the chance that `modprobe` loads a
different build under the same name. It does not prevent it:
`srcversion` alone cannot
tell two builds of the same source apart. The tool cannot read the build-id
of the installed file, so the build-id is compared only between the unloaded
and the reloaded module.

The reload runs `modprobe` with the same parameters, so a device restriction
such as `pci_target` is kept instead of silently widened. After a reload that
exits with status zero, the test checks that the module is loaded, that
`srcversion` and the build-id are unchanged, and that the parameters read the
same. A zero exit status from `modprobe` alone is not accepted. A mismatch is
recorded as a failed reload. The module stays loaded then, so no recovery
command is printed for it. If `modprobe` exits nonzero, those checks are
skipped. The same applies to an `rmmod` that times out: the module may or may
not be gone, so the capture records the observed driver state. In every failure
the tool prints recovery advice only when the module is not confirmed loaded.
It names the parameters the module had before the cycle, for example
`modprobe nvidia_rs pci_target=0000:01:00.0`, and the capture records them.
Load the module as root with those parameters (or with your `modprobe.d`
configuration if it holds them), then check `/sys/module/MODULE/parameters`
before using the GPU. A bare `modprobe MODULE` or a reboot applies only the
`modprobe.d` configuration: if a restriction such as `pci_target` was set only
for the running load (for example after installing with `CONFIGURE_MODPROBE=0`),
it is lost and the driver can claim other GPUs.
A failed cycle keeps its unload timing but compares as
partial. Because it runs as root, `--module-cycle` cannot be combined with
`--llm`. Run the LLM test in a separate invocation as a normal user.

## llama.cpp inference

CUDA inference is opt-in for both full and quick runs. Add `--llm` to include
inference, or use `run --only llm` to run inference alone. Allow several
minutes and roughly 2 GB of downloads on the first run. On Linux x86-64
the benchmark fetches llama.cpp b13304, its
CUDA 12.8 runtime libraries, and Qwen2.5-1.5B-Instruct Q4_K_M (Apache-2.0,
1.12 GB). Allow extra disk space for the extracted libraries and any fallback
build. The default model is sized for 3 GB and
4 GB cards. The test skips when free GPU memory is below its estimate for
the weights, KV cache and working buffers.

Files are cached in `${XDG_CACHE_HOME:-~/.cache}/nvdriver-bench` or the folder
given by `--cache-dir`. The tool creates the cache and everything it extracts
or builds owner-only. An existing cache folder that you own is tightened in
place (group/other write removed, with a one-line notice). Extracted llama.cpp
programs and libraries are different: a cached tree is reused only if it is
owned by you and nothing in it is group/other writable. A tree that was
writable by others is deleted and extracted or built again from the verified
download, because removing the write bit does not prove its contents are
unchanged. A tree with entries owned by someone else, a symlinked cache entry,
or a link that leaves the tree is refused. The lock, partial-download and
downloaded files are opened without following symlinks and must be regular
files you own. An archive is extracted from a private copy made while it is
hashed, never by reopening the cache entry after it was verified.
Downloads can resume and are checked against the size
and SHA-256 in [the manifest](../tools/driver_bench_llm.py). The source fallback
archive is pinned by size and SHA-256 too: a mismatch fails the fetch, and a successful
fallback records `verified: true`.
`--offline` (also `--no-download`) uses cached or local files and prints the
manifest URL when a needed file is missing. Copy manually fetched files into
the cache under their manifest names.

Use `--llama-bin DIR` for a local build and `--llm-model PATH` for a local
GGUF. The benchmark also recognizes `LLAMA_BENCH`, `LLAMA_COMPLETION`,
`LLAMA_MODEL`, and `CUDA_LIB_DIR`. A local llama.cpp is used only when you
name it with `--llama-bin`, `LLAMA_BENCH` or `LLAMA_COMPLETION`. A build under
`target/llama.cpp/build/bin` is not picked up automatically, and the pinned,
hash-checked downloads are used otherwise. Run only a local build you trust:
it is recorded as unverified. Use the same build and GGUF on both drivers.
Model paths with a comma are linked under a comma-free name in a temporary
folder, because `llama-bench` splits `-m` at commas.

On Maxwell (sm_50/52), Pascal (including sm_61) and Volta, use CUDA 12.x.
CUDA 13 dropped offline compilation for architectures below sm_75. If
the pinned binary reports no kernel image for the card, the test skips with
a message unless you also pass `--allow-source-build`. With that opt-in, the
tool runs a local CMake build of the pinned source for that card's compute
capability when it finds a compatible `nvcc`. The build takes several more
minutes and its result is cached in the private cache folder.
`run --list --json` lists both `--allow-source-build` and `--llama-bin` under
`extra_opt_ins` with a question to ask first. For a manual CUDA build, use
`-DGGML_CUDA=ON -DCMAKE_CUDA_ARCHITECTURES="50;52;61;70;75;80;86;89"`,
trimming the list to your card. Use `-DGGML_VULKAN=ON` for a Vulkan build.

`--llm-backend vulkan` uses the pinned Vulkan build and requires the system
Vulkan loader and a GPU ICD. `--llm-backend both` measures both backends
independently. If multiple Vulkan devices have the same name, set
`LLAMA_VULKAN_DEVICE` to the correct device from
`llama-completion --list-devices`. The selected device's PCI address must
match the CUDA device in the model-load diagnostics before the benchmark
accepts rates or a completion digest.

The capture includes the model SHA-256, build and backend, GPU compute
capability, artifact verification status, and the model load time and CUDA
model buffer size where llama.cpp reports them. `pp512` measures processing
a 512-token prompt and `tg128` measures generating 128 tokens. The SHA-256
of a fixed greedy completion checks text agreement.

The LLM test is an end-to-end indicator, not a driver micro-benchmark.
The default workload uses a pinned third-party llama.cpp build and model.
Compare pp512/tg128 speed and the output hash across drivers. Model load time
(`load_ms`) depends on storage and page cache. The tool reads the model once
before the timed load and records `page_cache_warmup_done`, but it cannot
confirm that the pages stayed cached during that load. The comparison shows
the raw timings and always marks the row **not comparable**. The row is
excluded from improvement and regression counts and rankings.

## Read and share the comparison

The grouped tables show the median and 95th percentile (p95) to three
significant digits, and the ratio B/A.
Incomplete rows show the successful/requested sample count when they have a
measurement. JSON retains the original numbers and units. Higher is better
for bandwidth and token rates. Lower is better for latency. A complete,
comparable result is **within noise** if the absolute median difference is
at most 5% of A's median, or if the medians are within a factor of 2 of each
other and the difference is at most the larger median-to-p95 gap. Use
`compare --min-effect PCT` to change the effect floor. The summary counts
unusable comparisons as unavailable and ranks up to five improvements and
regressions by the size of their slowdown or speedup. **Output differs**
means the greedy text hashes differed.

The BAR1 test measures CPU access to device memory mapped through PCIe
DMA-BUF. NVIDIA added discrete-GPU DMA-BUF `mmap` support in CUDA 13.3.
Older drivers can reject attribute 152, and DMA-BUF export support alone
does not establish CPU mapping support. The test reports an unsupported
skip for these configurations.
[CUDA 13.3 feature archive](https://docs.nvidia.com/cuda/cuda-features-archive/#cuda-13-3)

To contribute results, generate local sharing files and review them before
posting. The report command also accepts a single capture. The raw capture
keeps the full kernel release (`uname -r`). The sharing files keep its numeric
release and known distribution suffix parts, such as `-155-generic`, `-pve`,
`.fc41.x86_64` or `-microsoft-standard-WSL2`, and show any other suffix part,
for example a local version naming the machine, as `redacted`.

```sh
python3 tools/driver_bench.py report stock.json nvdriver.json --out-dir share
python3 tools/driver_bench.py report nvdriver.json --field-report --out-dir share-field-report
```

The field report links to the result from `docs/` by default. Use
`--field-report --result-link ./<slug>.json` when the field report sits next
to the JSON file.

The tool never uploads results. Use the Benchmark field of the existing
GPU bring-up issue form, or include the result in a field report PR.
[Contribute benchmark results](../benchmarks/results/README.md) · [Field report guide](FIELD_REPORTS.md)

## For AI agents and scripts

- Read `python3 tools/driver_bench.py --list --json` for the test catalogue.
  Download sizes and timings are estimates for the default test configuration.
- Ask the user before enabling an opt-in or driver-unloading test. Use
  the catalogue’s `ask_user` text and pass `--yes` only with their consent.
  Entries can also list `extra_opt_ins`, such as `--allow-source-build` (compile
  llama.cpp from the pinned source) and `--llama-bin DIR` (run a local build).
  Ask for each one separately and add its flag only if the user agrees.
- Never combine `--module-cycle` with `--llm`. They need separate invocations.
  A `--module-cycle` run contains only the module test and needs the user to
  unbind the GPU first; ask the user to do that, do not do it for them. Run it
  once with the GPU still bound first: ask for the unbind only if that run is
  refused as `module_in_use`.
- The benchmark runs without prompts, including when stdin has no TTY.
  LLM inference requires `--llm` or `--only llm`. A driver unload/reload
  requires `--module-cycle --yes` and root.
- Exit codes are `0` for success, `1` for an error or an unsuccessful capture,
  `2` for invalid CLI usage, and `130` for an interrupted capture.
- `run` writes the raw capture to `driver-bench.json` unless you pass `--out`.
  `report` writes the scrubbed `result.json` in `--out-dir` (current directory
  by default).
