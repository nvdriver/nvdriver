# GPU field reports

Add your report as `docs/FIELD-REPORT-<gpu>-<environment>.md`.
Use the [RTX 500 Ada Laptop VFIO report](FIELD-REPORT-rtx-500-ada-laptop-ad107-vfio.md)
as an example of how to record an installation and its observed results.

- Record the date, GPU model, PCI vendor/device ID, VRAM, bare-metal or VFIO
  setup, distro, kernel, driver and userspace versions, and nvdriver commit.
- Describe the steps needed to reproduce the setup and what works. Include
  workload results and relevant log excerpts.
- Document rough edges and untested paths. Identify which results were
  observed on physical hardware and which came from source analysis.
- List the verification performed and the hygiene scan results. Review logs,
  commands, and attachments for hostnames, user names, local paths, GPU
  UUIDs, serials, and network addresses before posting.

## Required benchmark

Every GPU field report PR must include a benchmark run. Use the
[driver benchmark guide](DRIVER_BENCHMARK.md) to capture it. A single-driver
capture is sufficient when you have no stock baseline.

```sh
python3 tools/driver_bench.py run --llm --out nvdriver.json
python3 tools/driver_bench.py report nvdriver.json --field-report --out-dir share
# If you also captured stock with run --llm --out stock.json
python3 tools/driver_bench.py report stock.json nvdriver.json --field-report --out-dir share
```

Drop `--llm` if the roughly 2 GB download or several minutes of extra runtime is a problem.

Review the files and paste `field-report-benchmark.md` into the report. Add
the scrubbed `result.json` at the printed path under
`benchmarks/results/<arch>/` so the Benchmark section link resolves. The file
name includes a short digest of the scrubbed result, so keep the printed name.
Regenerate the index with `python3 tools/benchmark_results_table.py`.
[Contribution and privacy details](../benchmarks/results/README.md)
