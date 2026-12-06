# THERM client hook stores (`+0x2f8` / `+0x160`) — 2026-12-06

Follow-up to `therm-client-callback-20261206.md` §9. The reads in
`_nv016254rm` are confirmed; this note records the store-site search and
what is still open.

## Reads (confirmed)

- `_nv016254rm` (ELF `0xa689c0`): `[client+0x160]` at ELF `0xa68a8?` and
  `[client+0x2f8]` at ELF `0xa68a81` (Ghidra `0x6bd8291`), where
  `client = *(gpu+0x2078)` and `+0x2f8` is called as
  `fn(gpu, client)`.

## Store search

A full instruction scan (`DumpClientStores.java`, `DumpClientStores2.java`)
over the closed driver found:

- `_nv020152rm` (ELF `0x1ffcb0`, Ghidra `0x636f7ee`): `R14 = RDI` at
  `0x1ffcbb`, then the same pointer is stored at `+0x48`, `+0xc0`,
  `+0x148`, `+0x258`, `+0x2f8` (`0x1fffde`) and `+0x370`. This is a large
  generic object constructor; the `+0x2f8` field is the **first
  argument**, not an immediate function address.
- The constructor is not called directly: the only relocation naming it is
  `0xb40c97 R_X86_64_32S _nv020152rm`. Disassembly shows it is the immediate
  of `movq $_nv020152rm, 0x140(%rdi)` inside `_nv005865rm` (ELF `0xb3ee70`,
  at `+0x1df0`), i.e. a **client-type registration** stores the constructor
  at `client_type+0x140`, not a call.
- `_nv059175rm` (ELF `0xa827c0`) is a sub-object constructor, not the
  client: it sets `+0x160 = _nv016267rm`, `+0x168 = _nv016266rm`,
  `+0x170 = _nv059160rm`, `+0xd8 = _nv059221rm` on the object returned by
  its indirect allocation. `_nv016267rm` is a getter
  (`return *(u8*)(param_2+0x150)`); `_nv016266rm` writes `+0x154`/`+0x15c`.
  These are a different object's `+0x160` fields, not the THERM client's.

## Conclusion

The `+0x2f8` field is the constructor's first argument. The constructor is
registered at `client_type+0x140` by `_nv005865rm`; the generic client init
that calls `[client_type+0x140]` supplies the hook. The `+0x160` client hook
is not the sub-object getter above. Next offline step: find the generic
client init that calls `[client_type+0x140]` and identify the first argument
(the hook) for the THERM unit `0x14`.

## Follow-up: constructor call scan

`DumpCtorCall.java` scanned the whole program for `MOV reg,[base+0x140]`
(or `+0x160`) followed by `CALL reg` within 8 instructions: **0 hits**. The
constructor is therefore not reached by a simple load/call pair in this
object; the caller either copies the pointer elsewhere or the call is
further away. The exact hook identity remains open.

## Evidence

- Repo copies: `analysis/closed-driver-580/DumpClientStores.java`,
  `DumpClientStores2.java`, `DumpRegion.java`, `DumpCtorCall.java`.
- Working copies/dumps: `analysis/ghidra-gv100/scripts/`,
  `client-stores-dump.txt`, `client-stores2-dump.txt`, `region-dump.txt`,
  `ctor-call-dump.txt`.
- Binary: `/home/master/.cache/nvidia-580.178.04/extracted/kernel/nvidia/nv-kernel.o_binary`
