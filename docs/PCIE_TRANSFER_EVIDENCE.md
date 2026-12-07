# PCIe transfer evidence

Use `tools/perf_bench.py` on an authorized, isolated test GPU. The existing top-level bandwidth fields retain synchronized **batch** wall-time measurements; `transfer_evidence` adds separately timed, per-copy synchronized samples. The latter include API submission and synchronization overhead and must not be compared directly to batch results. Both builds must use the same benchmark revision, initialized buffers, sizes, warmups, GPU, configuration and workload. The pinned-buffer first touch, destination reset before each measured phase and full constant-pattern checks of each phase's final output occur outside timed regions. Individual intermediate copies are not independently validated; a subsequent successful copy can mask an earlier failure. A failed transfer check fails the benchmark; constant-pattern checks detect some corruption/no-op failures but do not prove general memory correctness.

When `tools/pcie_link_profile.py` is available, collect its schema-2 read-only link samples concurrently on the same host and boot, including the actual CUDA PCI BDF. The benchmark records the context's PCI identity when libcuda supports the query; unknown identity is not treated as matched. Sample sufficiently frequently and collect idle and loaded intervals. The ephemeral boot hash correlates clock domains; review/remove identifying metadata before public sharing. It is not proof of authenticity.

After both captures are complete:

```sh
python3 tools/correlate_pcie_evidence.py transfer.json link-profile.json
```

The tool reports overlapping, fully contained and complete path observations for each host transfer direction. No contained observations means no defensible loaded link estimate. PCIe encoding ceilings are upper bounds, not effective DMA bandwidth. Neither allocation wall time nor synchronized transfer wall time isolates DMA mapping or copy engine hardware costs. D2D is intentionally not attributed to the PCIe link. Compare stock and candidate runs using matched captures and report uncertainty; never infer that a link, mapping or engine causes the deficit solely from these numbers.
