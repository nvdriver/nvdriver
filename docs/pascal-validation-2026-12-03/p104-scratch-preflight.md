# GP104 scratch reservation preflight

The early diagnostic is off unless gp104_scratch_preflight_mb is nonzero.
It applies to the GP104 at 0000:03:00.0 and requires RM PCI ID 10de:1b87.
Use gp104_scratch_confirmed_fb_mb for independently confirmed usable
framebuffer capacity in MiB. The preflight compares it with live CSTATUS
and checks that CSTATUS stays stable around two identical WPR snapshots.
The indexed WPR selector is restored and read back.

Use the offline gp104_top_reservation example with CURRENT_LIMIT_MIB=0
to compute this preflight's placement from the native framebuffer top.
Configure the existing per-BDF vram_limit_mb_map entry no higher than its
reported ceiling and at least 256 MiB. The preflight checks the actual
configured bounds for LiveEngine, RM VideoRegion and UVM publication.
It rejects absent capacity, unstable or invalid WPR, overlap, and an
unsafe or missing ceiling. It checks for no live or BAR1-retained RM
engine, no GPU-bound RM object or address space, no RM video region or
physical extent already issued, no UVM VM page tree, and no RM-UVM GPU descriptor. Those software checks do not
establish that previous drivers or firmware have stopped touching VRAM.

The range is registered only in the retained KernelGpu generation after
a second clean-owner check. No RM or UVM allocator is published in this
mode. An ordinary failure releases the pending claim. Unconfirmed WPR
selector restoration retains quarantine for that generation and refuses
a retry. PCI remove retires this software generation; it is not proof
of GPU reset or detach. No VRAM write or ACR/FECS command is issued.
The preflight deliberately ends first-open without a live runtime even
on success. Read bringup notes rather than interpreting the open errno
as a CUDA result.

| Note | Value |
| --- | --- |
| 4c470360 | Reserved start in MiB |
| 4c470361 | Reserved exclusive end in MiB |
| 4c470362 | Zero for registered, otherwise signed errno encoded as u32 |
| 4c470363 | Quarantine after an unverified selector restore |
| 4c470364 | Raw CSTATUS before the capacity check |
| 4c470365–4c470368 | Stable WPR words for selectors 2–5 after selector restoration |

## UVM PMA pin

The bridge forwards the physical page array to nv_rs_uvm_iface_pma_pin_pages.
It validates the null/count relationship and takes the RM API mutex.
UvmInterfaceRegistry::pma_pin_pages then checks the device handle,
a power-of-two page size and a nonempty array. It neither validates
each physical span against fb_size_bytes nor tracks a new allocation.
PMA allocation has a separate framebuffer-end check.

The opt-in UVM descriptor can carry the exact GPU registry generation
and scratch range. PMA pin on that descriptor requires a live match
under the RM API mutex. It rejects unaligned or wrapping physical
pages and any intersection of the full page with the half-open scratch
range. A quarantined or unpublished generation cannot validate a pin.
Owner retirement closes PMA admission and reaps only that descriptor
after its handles and registration references drain. Standard
descriptors retain their existing pin behavior.

The guarded publisher requires a verified runtime with a registered
reservation. The early preflight does not call it or publish a PMA
descriptor.

Run the offline fixture with
python3 tests/offline/gp104_preflight_fixture.py under the workspace Rust
toolchain. It compiles the production claim and WPR algorithm against
an injected register backend and exercises the real UVM alloc/pin code.
