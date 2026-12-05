# GP104 scratch top reservation

This is an offline experiment for the P104-100 at 0000:03:00.0, PCI
10de:1b87. From the repository root, run the gp104_top_reservation Rust
example with --reserve and the BDF, packed PCI vendor/device word, BOOT0,
LOCAL_MEMORY_RANGE (0x100ce0), current effective VRAM limit in MiB (0 for
unlimited), requested scratch size in MiB, and the four 0x100cd4
readbacks in the order WPR1 low/high, WPR2 low/high (selectors 2, 3, 4, 5).
Capture inputs on the same GPU in a quiescent state. A valid capacity
register alone does not establish that memory initialization completed.

The example performs no device I/O. It picks a whole-MiB interval below
the native legacy top guard and above the native VideoRegion. It rejects
overlap with either WPR region. The scratch start is the common exclusive
ceiling for all driver-visible VRAM in this experiment. Encode it as the
existing vram_limit_mb_map entry for this BDF, replacing any old entry for
this BDF and preserving the other entries. Apply it before RM/UVM publication on a clean owner;
there is no change when the setting is absent.

With that setting, activate_legacy_runtime passes the same capped size to
LiveEngine::activate_legacy, legacy_vram_window for RM VideoRegion, and
UVM registration. The legacy cursor is exclusive. RM VideoRegion.last
and the UVM max_allocatable_address are inclusive. --check-bounds
accepts those three measured bounds in that order. A successful check only
establishes upper bounds on those issuance paths for the supplied state.
Existing allocations, CPU mappings, PMA pins and other engine references
must still be excluded before handing the range to a scratch caller.

The uncapped UVM PMA path can issue pages above the legacy cursor.
Preserving an existing UVM registration and changing the reported size
does not revoke its previous allocations. UVM PMA pin validation accepts
caller-supplied pages and does not apply the issuance ceiling. This
experiment does not modify pin admission, reset a GPU, or connect ACR or FECS.
