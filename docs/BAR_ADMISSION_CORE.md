# BAR resource admission core

`nv_rs_core::gpu::bar_admission` compares PCI configuration and resource facts
for the prepared TU106 (`10de:1f42`) and GA104 (`10de:2489`) profiles. It is a
portable prerequisite for a native startup check. This change does not connect
it to boot, change configuration, resize a BAR, apply a ROM plan, or grant access
to another process's resources.

The caller supplies an owned `Reader` and durable `Snapshot` storage. The reader
must report the actual allocated resource parents and the original BAR0 mapping
address and extent. A containing bridge aperture alone does not establish parent
ownership. The caller must also provide serialization and maintain the PCI and
mapping owners throughout the operation; matching numbers cannot provide those
lifetime guarantees.

`capture` reads configuration and the ReBAR capability, then repeats identity,
resource and selected configuration observations to reject drift. Its `Result`
is authoritative. `Snapshot::complete` means collection reached validation;
validation can still reject that complete snapshot. Partial or rejected snapshots
can be retained as diagnostic evidence but must not admit startup or MMIO.

`validate` checks the supported identity, resource ranges and parent bounds,
BAR encodings, mapped BAR0 geometry, MEMORY enablement, ReBAR size/support, and
the scoped TU106 override encoding. Unsupported identities are refused by this
helper; no global driver policy or product-family restriction is installed.

`retained` compares successful pre/post snapshots. It requires MEMORY and BME
after startup and permits BME to become enabled. Allocations, identities, BAR
addresses and ReBAR geometry must remain consistent. The TU106 override bits are
preserved while unrelated link-generation bits may change. GA104 is not required
to carry that TU106 override.

These checks establish consistency of supplied advertisement/allocation facts.
They do not prove physical BAR decode, successful firmware initialization, P2P,
DMA retirement, or safe cleanup of a live firmware owner. A future native caller
must supply those separate lifecycle and failure-handling contracts.

Four host tests use an ordinary in-memory `Reader` to cover matching profiles,
changed advertisement/resources, read failures and capability-chain errors, and
overflow/incomplete snapshots. No original-driver binary, ROM image, hardware
access or native startup consumer is part of this core change.
