# #189 follow-up: why the connector set is over-enumerated, and the DCB wiring that never landed

Checked against `master` `3ab7efc6` in a local checkout on 2026-12-06.

## 1. The connector count is the popcount of the NV0073 display mask

`kernel-open/nvidia-modeset/nvidia_rs_modeset.c`, `kms_query_connectors()`:

```c
head_mask = (dev->num_heads >= 32) ? 0xffffffffU : ((1U << dev->num_heads) - 1U);

if (dev->rm_disp_ready) {
        ...  NV0073_CMD_SYSTEM_GET_SUPPORTED -> sup.display_mask ...
        supported_mask = sup.display_mask;
}

for (bit = 0; bit < 32 && count < max_conns; bit++) {
        u32 dpy_id = 1U << bit;
        if (!(supported_mask & dpy_id))
                continue;
        c = &out_conns[count];
        c->physical_index = count;
        c->sor_index = count % (dev->caps.max_sors ? dev->caps.max_sors : 4);
        ...
}
```

One connector per set bit of the display mask, and both the connector index
(`physical_index`) and the SOR are derived from that loop counter — not from the
board. `nvidia_rs_drm.c` then creates exactly `conn_count` connectors
(`nv_dev->num_connectors = conn_count`, ~line 2967).

That produces precisely the observed 7 DP + 1 HDMI: eight set bits, one of which maps
to HDMI through `kms_map_nv0073_connector_type()` / `GET_CONNECTOR_DATA`, the rest
defaulting to DP. The live sink landing on `DP-6` is the same shift.

Display-mask bits are display IDs, not physical connectors. Stock collapses them per
DCB entry, which is why it reports 3 DP + 1 HDMI.

## 2. The DCB wiring was dropped at merge, not merged broken

`display_outputs::enumerate` exists and is tested, but nothing calls it:

- no caller of `display_outputs` outside `src/nvidia/src/gpu/display_outputs.rs`
- no `board_ports` / `configure_board_ports` / `nv_rs_board_port` anywhere in `src/`
  or `kernel-open/`

Git shows why. Commit `93486cf5` "Carry the board connector list in the live display
state" added `BoardPort`/`BoardPorts`, the `board_ports` field on
`DisplayEngineState`, `configure_board_ports()`, the `nv_rs_modeset_board_ports()`
export, and `struct nv_rs_board_port` in `nv_modeset_abi.h` (+90/+41/+15 lines
across `display_channels.rs`, `modeset_ffi.rs`, `nv_modeset_abi.h`), and changed
`configure_live_display()` to derive heads/windows from the display profile and pass
`connected_display_mask = 0` — presence is board data, connection is hotplug state.

```sh
git merge-base --is-ancestor 93486cf5 0f8299f4   # -> false: not in #446
git show 0f8299f4:src/nvidia/src/gpu/display_channels.rs | grep -c configure_board_ports  # -> 0
```

So #446 merged the parser alone. The DCB table cannot be the cause of the current
over-enumeration, because it never reaches the connector array — that part of the
hypothesis in the TU106 report does not apply to this tree.

## 3. Why the count differs between builds

`configure_live_display()` passes a per-SKU constant:

```rust
disp_mut().configure_display(family, 4, 0xff, 0x0f, &[]);
//                                 ^heads ^window  ^connected_display_mask = 4 bits
```

Four bits, i.e. four connectors, on current master. An observed `conns=8` therefore
means the `GET_SUPPORTED` mask on that build carried eight display IDs (RM-supplied,
or a different constant at `f3862b63`) — the connector count is whatever that mask
says, which is the underlying defect regardless of the number.

## 4. What the fix needs

1. A source for the DCB image at configure time (PROM read, VFCT, or ACPI `_ROM`).
   This is the open design question; the dropped patch deliberately did not guess it.
2. Connector **presence and type** from `display_outputs::enumerate` (one per DCB
   entry), **status** from the NV0073 connect-state mask, and the display-mask path
   kept as the fallback for emulated and headless SKUs.
3. Restore the dropped plumbing as the vehicle: `BoardPort`/`BoardPorts`,
   `configure_board_ports()`, `nv_rs_modeset_board_ports()`, `struct nv_rs_board_port`,
   then a `kms_query_connectors()` branch that prefers board ports when they exist.

## 5. Data that would settle the remainder

The raw `supported_mask` from `NV0073_CMD_SYSTEM_GET_SUPPORTED` on the TU106, plus a
VBIOS dump, would confirm the bit-to-connector mapping (4 on a 4-connector board vs 8
as observed) and give the parser its first real DCB image as a fixture.
