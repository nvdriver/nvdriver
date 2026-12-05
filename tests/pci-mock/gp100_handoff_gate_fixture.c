// SPDX-License-Identifier: MIT
#include <assert.h>
#include <stdbool.h>
#include <stdint.h>
typedef uint32_t u32;
#include "../../kernel-open/nvidia/gp100_handoff_gate.h"

int main(void)
{
    assert(nv_rs_gp100_completed_checkpoint_gate(0, 5, true, 9, 2, 0x209, 0));
    assert(!nv_rs_gp100_completed_checkpoint_gate(1, 5, true, 9, 2, 0x209, 0));
    assert(!nv_rs_gp100_completed_checkpoint_gate(0, 4, true, 9, 2, 0x209, 0));
    assert(!nv_rs_gp100_completed_checkpoint_gate(0, 5, false, 9, 2, 0x209, 0));
    assert(!nv_rs_gp100_completed_checkpoint_gate(0, 5, true, 8, 2, 0x209, 0));
    assert(!nv_rs_gp100_completed_checkpoint_gate(0, 5, true, 9, 0, 0x209, 0));
    assert(!nv_rs_gp100_completed_checkpoint_gate(0, 5, true, 9, UINT32_MAX, 0x209, 0));
    assert(!nv_rs_gp100_completed_checkpoint_gate(0, 5, true, 9, 0xbadf0002, 0x209, 0));
    assert(!nv_rs_gp100_completed_checkpoint_gate(0, 5, true, 9, 0xbad00002, 0x209, 0));
    assert(!nv_rs_gp100_completed_checkpoint_gate(0, 5, true, 9, 0xbad7fff2, 0x209, 0));
    assert(!nv_rs_gp100_completed_checkpoint_gate(0, 5, true, 9, 0xbad00202, 0x209, 0));
    assert(!nv_rs_gp100_completed_checkpoint_gate(0, 5, true, 9, 2, 0x208, 0));
    assert(!nv_rs_gp100_completed_checkpoint_gate(0, 5, true, 9, 2, 0x209, 1));
    return 0;
}
