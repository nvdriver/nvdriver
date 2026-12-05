/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_GP100_HANDOFF_GATE_H
#define NV_RS_GP100_HANDOFF_GATE_H

/* DEVINIT completion is not memory admission. It permits only entry into the
 * separate two-snapshot FBPA handoff gate. */
static inline bool nv_rs_gp100_completed_checkpoint_gate(u32 error, u32 state,
        bool consumed, u32 phase, u32 post, u32 cstatus, u32 memory_ready)
{
    return error == 0 && state == 5 && consumed && phase == 9 &&
           post != (u32)-1 && (post >> 20) != 0xbad && (post & 2) != 0 &&
           cstatus == 0x209 && memory_ready == 0;
}

#endif
