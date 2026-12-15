# Exact opt-in BAR script plan

`gpu::bar_script_override` prepares one private, fixed binary registry value
after [portable BAR admission](BAR_ADMISSION_CORE.md). It has no native caller,
module parameter, encoder integration, firmware upload or ROM write in this
change. Adding the module does not enable the behavior.

## Caller contract

1. Keep the feature disabled by default. `requested` accepts an explicit opt-in
   only for the paired TU106 chip `0x166` and PCI identity `10de:1f42`; a partial
   identity match refuses. Disabled and other-target calls select no plan.
2. Retain the exact PCI/resource owner and an admitted snapshot. `prepare`
   additionally requires subsystem `1043:871d`, class/revision `0x030000a1`,
   8 GiB BAR1, TU override `0xb80`, capability `0x3fc00` and control `0xd01`.
3. Compute the full SHA-256 of the same immutable, owned 1 MiB cached ROM passed
   to `prepare`. The module compares the supplied digest with `ROM_SHA256` and
   verifies the original PCIR, BIT, version and script spans. It does not compute
   that digest or authenticate a caller-supplied digest independently of ownership.
4. Before upload, verify the entire selected `.fwimage` against
   `FWIMAGE_SHA256` using `firmware_matches`. This separate caller obligation is
   not enforced by `prepare`; neither successful ROM preparation nor a filename
   proves the requested firmware image was checked.
5. Only a successful `Plan` may reach a release-supported typed binary registry
   encoder. The sole name is `romOverride00`; its exact 14-byte payload is
   `900643007948d8000004811b0000`. It selects one nonwildcard BIOS version and
   a four-byte value at offset `0xd848`. There is no caller-selected offset,
   count or payload. The zero-initialized default Plan is invalid, and `payload`
   rejects it. An encoder error must not publish partial output.
6. Native integration must still perform final post-GMC BAR admission before
   readiness and retain the complete owner on unresolved admission failure.
   Registry transport, release support and the failure-owner lifecycle are
   separate dependencies, not implementations supplied by this module.

The input ROM is never modified. The bounded scalar digest comparison retains
the kernel code-generation constraint documented beside it. These predicates
establish an exact input plan, not firmware execution, physical BAR decoding,
P2P correctness or DMA retirement.

## Portable coverage

The three module-local tests preserve exact profile/payload, original span,
scalar comparison, zero-plan and refusal cases. They use synthetic ordinary RAM
and supplied digest values; they do not exercise a hash backend, registry
transport or hardware. Validation of this new source head is pending separately.
