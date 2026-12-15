# Typed registry transport for the exact BAR script Plan

This portable adapter depends on the shared four-entry native boot registry
(T01) and the [private exact Plan](BAR_SCRIPT_PLAN.md) (T17b). It adds no native
caller or setting. The existing `native_boot_registry` and generic
`encode_system_info` implementation are unchanged.

`native_boot_registry_with_bar_script(resize, None)` retains exactly the four
base entries and caller-selected resize 0/1 on every profile. This includes the
helpers' existing fallback behavior; it does not enable an R580 NVKV boot path.

With a Plan, construction validates its payload first, then requires the actual
effective profile to be the canonical `620.85.02` profile. A zero Plan returns
`InvalidPlan`; a valid Plan on an unsupported or absent profile returns
`UnsupportedProfile`. No output buffer is touched during construction.

The returned `NativeBootRegistry` has private storage and a read-only `as_slice`.
Its first four entries remain unchanged; the sole possible fifth entry is
`romOverride00` with the Plan's borrowed 14-byte binary payload. The Plan must
outlive the registry and encoding. An unused fifth storage slot is outside the
slice, not an empty registry key. Callers cannot supply another key, count,
offset or payload through this adapter.

Pass the returned slice unchanged to `SystemInfo::registry`, with the effective
profile held fixed through encoding. Only `encode_system_info` success supplies
a publishable word count. An encoding error may leave partial bytes, including
completed base entries or the added name; this change does not make the generic
encoder transactional or alter its stock skip rules.

Native opt-in, hashing of the same immutable owned ROM and selected firmware
image, admission before readiness and complete retained failure ownership remain
separate caller prerequisites. Native borrowed-workspace integration is outside
this change. The retained `inline(never)` constructor boundary is not proof of
stack-frame or relocation limits for a future native caller.

The preserved tests compare no-Plan bytes, an independent six-word/48-byte R620
suffix, name/value count, embedded NULs, padding and refusal/bounds behavior using
the real portable encoder/decoder. Exact-head execution is pending separately.
Synthetic Plan inputs and encoder output do not prove firmware consumption,
physical BAR decoding, P2P correctness or DMA retirement.
